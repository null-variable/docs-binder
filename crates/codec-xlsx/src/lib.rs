//! Reads XLSX workbooks: values as the original app saved them, and formulas.

use std::{collections::HashMap, sync::Arc};

use codec_opc::{OpcError, Package};
use model::grid::{At, Cell, CellError, Formula, MAX_COLUMNS, MAX_ROWS, Sheet, Value, Workbook};
use quick_xml::{
    Reader, XmlVersion,
    escape::resolve_predefined_entity,
    events::{BytesStart, Event},
};

#[derive(Debug, thiserror::Error)]
pub enum XlsxError {
    #[error(transparent)]
    Opc(#[from] OpcError),
    #[error("invalid workbook XML: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("invalid workbook: {0}")]
    Malformed(&'static str),
}

type Result<T> = std::result::Result<T, XlsxError>;

pub fn read(bytes: Vec<u8>) -> Result<Workbook> {
    let mut package = Package::open(bytes)?;
    let main = package.main_part()?;
    let mut list = SheetList::default();
    walk(&package.part(&main)?, &mut list)?;
    if !list.is_workbook {
        return Err(XlsxError::Malformed("the main part is not a workbook"));
    }
    let relations = package.relations(&main)?;
    let mut strings = Strings::default();
    if let Some(r) = relations.iter().find(|r| r.is("/sharedStrings")) {
        walk(&package.part(&r.target)?, &mut strings)?;
    }
    let mut book = Workbook {
        sheets: Vec::new(),
        from_1904: list.from_1904,
    };
    for (name, id) in list.sheets {
        let relation = relations.iter().find(|r| r.id == id);
        let relation = relation.ok_or(XlsxError::Malformed("a sheet has no part"))?;
        let mut sheet = SheetReader::new(name, &strings.all);
        // Sheets that are a single chart have no cells.
        if relation.is("/worksheet") {
            walk(&package.part(&relation.target)?, &mut sheet)?;
        }
        book.sheets.push(sheet.sheet);
    }
    Ok(book)
}

/// Takes in a part from start to end. Names are without prefix.
trait Visitor {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()>;
    fn text(&mut self, _text: &str) {}
    /// Also called for elements without content.
    fn end(&mut self, _name: &str) -> Result<()> {
        Ok(())
    }
}

fn walk(xml: &str, visitor: &mut impl Visitor) -> Result<()> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    loop {
        match reader.read_event()? {
            Event::Start(e) => {
                let name = e.local_name();
                // How to pronounce the text, which is not part of it.
                if name.into_inner() == "rPh" {
                    reader.read_to_end(e.name())?;
                    continue;
                }
                depth += 1;
                visitor.start(name.into_inner(), &e)?;
            }
            Event::Empty(e) => {
                let name = e.local_name();
                visitor.start(name.into_inner(), &e)?;
                visitor.end(name.into_inner())?;
            }
            Event::End(e) => {
                depth = depth.saturating_sub(1);
                visitor.end(e.local_name().into_inner())?;
            }
            Event::Text(t) => visitor.text(&t.xml10_content()),
            Event::CData(t) => visitor.text(&t.xml10_content()),
            Event::GeneralRef(r) => match r.resolve_char_ref()? {
                Some(c) => visitor.text(c.encode_utf8(&mut [0; 4])),
                None => visitor.text(
                    resolve_predefined_entity(&r.xml10_content())
                        .ok_or(XlsxError::Malformed("unknown entity"))?,
                ),
            },
            Event::DocType(_) => return Err(XlsxError::Malformed("DTD is not allowed")),
            Event::Eof if depth > 0 => return Err(XlsxError::Malformed("unexpected end of XML")),
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

/// Calls `found` with the full name and the value of each attribute.
fn attributes(element: &BytesStart, mut found: impl FnMut(&str, &str)) -> Result<()> {
    for attribute in element.attributes().with_checks(false) {
        let attribute = attribute.map_err(quick_xml::Error::from)?;
        let value = attribute.normalized_value(XmlVersion::Implicit1_0)?;
        found(attribute.key.into_inner(), &value);
    }
    Ok(())
}

#[derive(Default)]
struct SheetList {
    is_workbook: bool,
    from_1904: bool,
    /// Names and relationship ids.
    sheets: Vec<(String, String)>,
}

impl Visitor for SheetList {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        match name {
            "workbook" => self.is_workbook = true,
            "workbookPr" => attributes(element, |name, value| {
                if name == "date1904" {
                    self.from_1904 = matches!(value, "1" | "true");
                }
            })?,
            "sheet" => {
                let (mut title, mut id) = (String::new(), String::new());
                attributes(element, |name, value| match name {
                    "name" => title = value.into(),
                    _ if name.ends_with(":id") => id = value.into(),
                    _ => {}
                })?;
                self.sheets.push((title, id));
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Default)]
struct Strings {
    all: Vec<Arc<str>>,
    open: String,
    is_text: bool,
}

impl Visitor for Strings {
    fn start(&mut self, name: &str, _: &BytesStart) -> Result<()> {
        self.is_text = name == "t";
        Ok(())
    }

    fn text(&mut self, text: &str) {
        if self.is_text {
            self.open += text;
        }
    }

    fn end(&mut self, name: &str) -> Result<()> {
        self.is_text = false;
        if name == "si" {
            self.all.push(unescaped(&self.open).into());
            self.open.clear();
        }
        Ok(())
    }
}

/// Characters that XML cannot store are written as `_x000D_`.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("_x") {
        let (before, code) = rest.split_at(i);
        out += before;
        let digits = code.get(2..6).filter(|_| code[6..].starts_with('_'));
        let digits = digits.filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
        let c = digits.and_then(|d| u32::from_str_radix(d, 16).ok());
        if let Some(c) = c.and_then(char::from_u32) {
            out.push(c);
            rest = &code[7..];
        } else {
            out += "_x";
            rest = &code[2..];
        }
    }
    out + rest
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Number,
    Shared,
    Text,
    Bool,
    Error,
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Value,
    Formula,
}

struct SheetReader<'a> {
    sheet: Sheet,
    strings: &'a [Arc<str>],
    /// First formula of each group of cells that share one.
    shared: HashMap<u32, (At, Arc<str>)>,
    /// The next cell, for files that do not give positions.
    next: At,
    is_in_cell: bool,
    kind: Kind,
    style: u32,
    value: String,
    formula: String,
    has_formula: bool,
    group: Option<u32>,
    reads: Option<Part>,
}

impl<'a> SheetReader<'a> {
    fn new(name: String, strings: &'a [Arc<str>]) -> Self {
        Self {
            sheet: Sheet::new(name),
            strings,
            shared: HashMap::new(),
            next: At { row: 0, column: 0 },
            is_in_cell: false,
            kind: Kind::Number,
            style: 0,
            value: String::new(),
            formula: String::new(),
            has_formula: false,
            group: None,
            reads: None,
        }
    }

    fn cell_value(&self) -> Result<Value> {
        let text = self.value.as_str();
        let is_missing = text.is_empty() && self.kind != Kind::Text;
        if is_missing {
            return Ok(Value::Empty);
        }
        Ok(match self.kind {
            Kind::Number => {
                let n = text.trim().parse().ok().filter(|n: &f64| n.is_finite());
                Value::Number(n.ok_or(XlsxError::Malformed("a cell has a wrong number"))?)
            }
            Kind::Shared => {
                let i = text.trim().parse::<usize>().ok();
                let string = i.and_then(|i| self.strings.get(i));
                let string = string.ok_or(XlsxError::Malformed("a cell has no text"))?;
                Value::Text(string.clone())
            }
            Kind::Text => Value::Text(unescaped(text).into()),
            Kind::Bool => Value::Bool(matches!(text.trim(), "1" | "true")),
            Kind::Error => match CellError::starting(text) {
                Some((error, _)) => Value::Error(error),
                None => Value::Text(text.into()),
            },
        })
    }

    // shortcut: the other cells of an array formula are read as plain values, link them to it with dynamic arrays
    fn cell_formula(&mut self, at: At) -> Formula {
        let first = self.group.and_then(|group| self.shared.get(&group));
        if let (true, Some((first, text))) = (self.formula.is_empty(), first) {
            return Formula {
                text: text.clone(),
                offset: (
                    at.row as i32 - first.row as i32,
                    at.column as i32 - first.column as i32,
                ),
            };
        }
        let text: Arc<str> = self.formula.as_str().into();
        if let Some(group) = self.group {
            self.shared.insert(group, (at, text.clone()));
        }
        Formula {
            text,
            offset: (0, 0),
        }
    }
}

impl Visitor for SheetReader<'_> {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        match name {
            "row" => {
                let mut row = Some(self.next.row);
                attributes(element, |name, value| {
                    if name == "r" {
                        row = value.parse::<u32>().ok().and_then(|r| r.checked_sub(1));
                    }
                })?;
                let row = row.ok_or(XlsxError::Malformed("a row has a wrong number"))?;
                self.next = At { row, column: 0 };
            }
            "c" => {
                let mut at = Some(self.next);
                (self.kind, self.style) = (Kind::Number, 0);
                attributes(element, |name, value| match name {
                    "r" => at = position(value),
                    "s" => self.style = value.parse().unwrap_or(0),
                    "t" => {
                        self.kind = match value {
                            "s" => Kind::Shared,
                            "b" => Kind::Bool,
                            "e" => Kind::Error,
                            "n" => Kind::Number,
                            _ => Kind::Text,
                        }
                    }
                    _ => {}
                })?;
                let is_inside = |at: &At| at.row < MAX_ROWS && at.column < MAX_COLUMNS;
                self.next = at
                    .filter(is_inside)
                    .ok_or(XlsxError::Malformed("a cell has a wrong position"))?;
                self.value.clear();
                self.formula.clear();
                (self.has_formula, self.group) = (false, None);
                self.is_in_cell = true;
            }
            "v" | "t" if self.is_in_cell => self.reads = Some(Part::Value),
            "f" if self.is_in_cell => {
                let (mut is_shared, mut group) = (false, None);
                attributes(element, |name, value| match name {
                    "t" => is_shared = value == "shared",
                    "si" => group = value.parse().ok(),
                    _ => {}
                })?;
                self.group = group.filter(|_| is_shared);
                self.has_formula = true;
                self.reads = Some(Part::Formula);
            }
            _ => {}
        }
        Ok(())
    }

    fn text(&mut self, text: &str) {
        match self.reads {
            Some(Part::Value) => self.value += text,
            Some(Part::Formula) => self.formula += text,
            None => {}
        }
    }

    fn end(&mut self, name: &str) -> Result<()> {
        match name {
            "row" => self.next.row += 1,
            "c" if self.is_in_cell => {
                self.is_in_cell = false;
                let at = self.next;
                let (value, style) = (self.cell_value()?, self.style);
                if self.has_formula {
                    let formula = self.cell_formula(at);
                    self.sheet.formulas.insert(at, formula);
                }
                let is_plain = value == Value::Empty && style == 0 && !self.has_formula;
                if !is_plain {
                    self.sheet.set(at, Cell { value, style });
                }
                self.next.column += 1;
            }
            "v" | "t" | "f" => self.reads = None,
            _ => {}
        }
        Ok(())
    }
}

/// Reads a position such as `AB12`.
fn position(name: &str) -> Option<At> {
    let letters = name.bytes().take_while(u8::is_ascii_uppercase).count();
    let (letters, digits) = name.split_at(letters);
    if !(1..=3).contains(&letters.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let column = letters
        .bytes()
        .fold(0, |n, b| n * 26 + u32::from(b - b'A' + 1));
    Some(At {
        row: digits.parse::<u32>().ok()?.checked_sub(1)?,
        column: column - 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn workbook(cells: &str) -> Vec<u8> {
        let kind = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let relation = |id: &str, name: &str, target: &str| {
            format!(r#"<Relationship Id="{id}" Type="{kind}/{name}" Target="{target}"/>"#)
        };
        let list = |relations: String| format!("<Relationships>{relations}</Relationships>");
        let parts = [
            (
                "_rels/.rels",
                list(relation("rId1", "officeDocument", "xl/workbook.xml")),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                list(
                    relation("rId1", "worksheet", "worksheets/other.xml")
                        + &relation("rId2", "worksheet", "/xl/worksheets/first.xml")
                        + &relation("rId3", "sharedStrings", "sharedStrings.xml"),
                ),
            ),
            (
                "xl/workbook.xml",
                r#"<workbook><workbookPr date1904="1"/><sheets>
                <sheet name="A &amp; B" sheetId="7" r:id="rId2"/>
                <sheet name="둘째" sheetId="1" r:id="rId1"/></sheets></workbook>"#
                    .into(),
            ),
            (
                "xl/sharedStrings.xml",
                "<sst><si><t>a &lt; b</t></si><si><r><rPr/><t>한</t></r><r><t>글_x000D_</t></r>\
                <rPh><t>no</t></rPh></si></sst>"
                    .into(),
            ),
            (
                "xl/worksheets/first.xml",
                format!("<worksheet><sheetData>{cells}</sheetData></worksheet>"),
            ),
            (
                "xl/worksheets/other.xml",
                "<worksheet><sheetData/></worksheet>".into(),
            ),
        ];
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in parts {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn reads_values_and_formulas() {
        let cells = r#"<row r="1"><c r="A1" t="s"><v>1</v></c><c r="B1" s="3"><v>1.5</v></c>
            <c r="C1" t="b"><v>1</v></c><c r="D1" t="e"><v>#N/A</v></c><c r="E1"/></row>
            <row r="3"><c r="B3"><f t="shared" ref="B3:B4" si="0">B1*2</f><v>3</v></c>
            <c r="C3" t="str"><f>A1&amp;"x"</f><v>y</v></c>
            <c r="D3" t="inlineStr"><is><t>in</t></is></c><c r="E3" s="2"/></row>
            <row><c><v>9</v></c><c r="B4"><f t="shared" si="0"/><v>0</v></c></row>"#;
        let book = read(workbook(cells)).unwrap();
        assert!(book.from_1904);
        let names: Vec<_> = book.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["A & B", "둘째"]);
        let sheet = &book.sheets[0];
        let value = |name| sheet.value(position(name).unwrap());
        assert_eq!(value("A1"), Value::Text("한글\r".into()));
        assert_eq!(value("B1"), Value::Number(1.5));
        assert_eq!(value("C1"), Value::Bool(true));
        assert_eq!(value("D1"), Value::Error(CellError::NotAvailable));
        assert_eq!(sheet.cell(position("E1").unwrap()), None);
        assert_eq!(value("C3"), Value::Text("y".into()));
        assert_eq!(value("D3"), Value::Text("in".into()));
        assert_eq!(sheet.cell(position("E3").unwrap()).unwrap().style, 2);
        assert_eq!(value("A4"), Value::Number(9.));
        let formula = |name| {
            let formula = &sheet.formulas[&position(name).unwrap()];
            (&*formula.text, formula.offset)
        };
        assert_eq!(formula("B4"), ("B1*2", (1, 0)));
        assert_eq!(formula("C3"), ("A1&\"x\"", (0, 0)));
        assert_eq!(sheet.formulas.len(), 3);
    }

    #[test]
    fn refuses_broken_cells() {
        for cells in [
            r#"<row r="0"/>"#,
            r#"<row r="1"><c r="XFE1"><v>1</v></c></row>"#,
            r#"<row r="1048577"><c><v>1</v></c></row>"#,
            r#"<row r="1"><c r="A1" t="s"><v>2</v></c></row>"#,
            r#"<row r="1"><c r="A1"><v>one</v></c></row>"#,
        ] {
            assert!(read(workbook(cells)).is_err(), "{cells}");
        }
    }

    #[test]
    fn escaped_characters_are_restored() {
        assert_eq!(unescaped("a_x000A_b_x005F_x000A_"), "a\nb_x000A_");
        assert_eq!(
            unescaped("_x00_x한글입니다_xD800_"),
            "_x00_x한글입니다_xD800_"
        );
    }
}
