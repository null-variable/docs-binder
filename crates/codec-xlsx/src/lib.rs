//! Reads XLSX workbooks: values as the original app saved them, and formulas. Saves changed cells.

mod save;
mod styles;

use std::{collections::HashMap, sync::Arc};

use codec_opc::{OpcError, Package};
use model::grid::{
    At, Cell, CellError, Formula, MAX_COLUMNS, MAX_ROWS, Sheet, Sizes, Value, Workbook,
};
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

/// Whether the file is a package with sheets. Does not unpack them.
pub fn is_workbook(bytes: Vec<u8>) -> bool {
    let relations = || {
        let mut package = Package::open(bytes)?;
        let main = package.main_part()?;
        package.relations(&main)
    };
    relations().is_ok_and(|all| {
        all.iter()
            .any(|r| r.is("/worksheet") || r.is("/chartsheet"))
    })
}

pub fn read(bytes: Vec<u8>) -> Result<Workbook> {
    let book = Xlsx::open(bytes)?.book;
    Ok(Arc::unwrap_or_clone(book))
}

/// A workbook with the file it came from.
pub struct Xlsx {
    package: Package,
    /// As it was read.
    book: Arc<Workbook>,
    /// Name of the part that lists the sheets.
    main: String,
    /// Names of the parts of the sheets.
    parts: Vec<String>,
}

impl Xlsx {
    pub fn open(bytes: Vec<u8>) -> Result<Self> {
        let mut package = Package::open(bytes)?;
        let main = package.main_part()?;
        let (book, parts) = workbook(&mut package, &main)?;
        Ok(Self {
            package,
            book: book.into(),
            main,
            parts,
        })
    }

    pub fn book(&self) -> &Arc<Workbook> {
        &self.book
    }
}

/// Reads the workbook and the names of the parts of its sheets.
fn workbook(package: &mut Package, main: &str) -> Result<(Workbook, Vec<String>)> {
    let mut list = SheetList::default();
    walk(&package.part(main)?, &mut list)?;
    if !list.is_workbook {
        return Err(XlsxError::Malformed("the main part is not a workbook"));
    }
    let relations = package.relations(main)?;
    let mut strings = Strings::default();
    if let Some(r) = relations.iter().find(|r| r.is("/sharedStrings")) {
        walk(&package.part(&r.target)?, &mut strings)?;
    }
    let target = |kind| relations.iter().find(|r| r.is(kind)).map(|r| &r.target);
    // Values matter more than looks, so broken styles do not keep the workbook from opening.
    let mut theme = styles::Theme::default();
    if let Some(xml) = target("/theme").and_then(|name| package.part(name).ok())
        && walk(&xml, &mut theme).is_err()
    {
        theme = styles::Theme::default();
    }
    let mut looks = styles::Styles::new(theme);
    if let Some(xml) = target("/styles").and_then(|name| package.part(name).ok())
        && walk(&xml, &mut looks).is_err()
    {
        looks = styles::Styles::default();
    }
    let mut book = Workbook {
        sheets: Vec::new(),
        styles: looks.cells,
        from_1904: list.from_1904,
        ..Workbook::default()
    };
    let mut parts = Vec::new();
    for (name, id, is_hidden) in list.sheets {
        let relation = relations.iter().find(|r| r.id == id);
        let relation = relation.ok_or(XlsxError::Malformed("a sheet has no part"))?;
        let mut sheet = SheetReader::new(name, &strings.all);
        // Sheets that are a single chart have no cells.
        if relation.is("/worksheet") {
            walk(&package.part(&relation.target)?, &mut sheet)?;
            match locked(package, &relation.target) {
                Ok(areas) => sheet.sheet.locked = areas,
                // Editing what cannot be read would break the file.
                Err(_) => sheet.sheet.is_protected = true,
            }
        } else {
            sheet.sheet.is_protected = true;
        }
        sheet.sheet.is_hidden = is_hidden;
        book.sheets.push(sheet.sheet);
        parts.push(relation.target.clone());
    }
    Ok((book, parts))
}

/// Areas of a sheet whose content is also stored with a table or pivot table.
fn locked(package: &mut Package, sheet: &str) -> Result<Vec<(At, At)>> {
    let mut areas = Areas::default();
    for relation in package.relations(sheet)? {
        if relation.is("/table") || relation.is("/pivotTable") {
            walk(&package.part(&relation.target)?, &mut areas)?;
        }
    }
    Ok(areas.0)
}

#[derive(Default)]
struct Areas(Vec<(At, At)>);

impl Visitor for Areas {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        if !matches!(name, "table" | "location") {
            return Ok(());
        }
        let (mut place, mut headers, mut totals) = (None, 1, 0);
        attributes(element, |name, value| match name {
            "ref" => place = area(value),
            "headerRowCount" => headers = value.parse().unwrap_or(1),
            "totalsRowCount" => totals = value.parse().unwrap_or(0),
            _ => {}
        })?;
        let (first, last) = place.ok_or(XlsxError::Malformed("a table has no area"))?;
        if name == "location" {
            self.0.push((first, last));
            return Ok(());
        }
        if headers > 0 {
            let row = first.row.saturating_add(headers - 1).min(last.row);
            self.0.push((first, At { row, ..last }));
        }
        if totals > 0 {
            let row = last.row.saturating_sub(totals - 1).max(first.row);
            self.0.push((At { row, ..first }, last));
        }
        Ok(())
    }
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

fn is_on(value: &str) -> bool {
    matches!(value, "1" | "true")
}

/// Twips of a column width given in characters. A digit of the usual font is 7 pixels wide.
// shortcut: other default fonts have other digits, measure them when columns are visibly off
fn column_width(characters: f64) -> u32 {
    let characters = characters.clamp(0., 255.);
    ((characters * 256. + 18.) / 256. * 7.).trunc() as u32 * 15
}

/// Twips of a row height given in points.
fn row_height(points: f64) -> u32 {
    (points.clamp(0., 409.5) * 20.).round() as u32
}

#[derive(Default)]
struct SheetList {
    is_workbook: bool,
    from_1904: bool,
    /// Names, relationship ids and whether they are hidden.
    sheets: Vec<(String, String, bool)>,
}

impl Visitor for SheetList {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        match name {
            "workbook" => self.is_workbook = true,
            "workbookPr" => attributes(element, |name, value| {
                if name == "date1904" {
                    self.from_1904 = is_on(value);
                }
            })?,
            "sheet" => {
                let (mut title, mut id, mut is_hidden) = (String::new(), String::new(), false);
                attributes(element, |name, value| match name {
                    "name" => title = value.into(),
                    "state" => is_hidden = value != "visible",
                    _ if name.ends_with(":id") => id = value.into(),
                    _ => {}
                })?;
                self.sheets.push((title, id, is_hidden));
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
            Kind::Bool => Value::Bool(is_on(text.trim())),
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

impl SheetReader<'_> {
    /// Reads what is about the whole sheet, its columns or areas.
    fn property(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        let sheet = &mut self.sheet;
        match name {
            "sheetView" => attributes(element, |name, value| {
                if name == "showGridLines" {
                    sheet.has_gridlines = is_on(value);
                }
            }),
            "pane" => {
                let (mut frozen, mut is_frozen) = ((0, 0), false);
                let count = |value: &str| value.parse::<f64>().map_or(0, |n| n as u32);
                attributes(element, |name, value| match name {
                    "ySplit" => frozen.0 = count(value).min(MAX_ROWS),
                    "xSplit" => frozen.1 = count(value).min(MAX_COLUMNS),
                    "state" => is_frozen = value.starts_with("frozen"),
                    _ => {}
                })?;
                if is_frozen {
                    sheet.frozen = frozen;
                }
                Ok(())
            }
            "sheetFormatPr" => {
                let (mut base, mut width, mut height) = (None, None, None);
                let mut is_hidden = false;
                attributes(element, |name, value| match name {
                    "baseColWidth" => base = value.parse::<f64>().ok(),
                    "defaultColWidth" => width = value.parse().ok(),
                    "defaultRowHeight" => height = value.parse().ok(),
                    "zeroHeight" => is_hidden = is_on(value),
                    _ => {}
                })?;
                // 5 pixels around the text, in steps of 8.
                let from_base =
                    |n: f64| ((n.clamp(0., 255.) * 7. + 5.) / 8.).ceil() as u32 * 8 * 15;
                if let Some(width) = width.map(column_width).or(base.map(from_base)) {
                    sheet.columns = Sizes::new(width);
                }
                if let Some(height) = height.map(row_height).or(is_hidden.then_some(0)) {
                    sheet.rows = Sizes::new(if is_hidden { 0 } else { height });
                }
                Ok(())
            }
            "col" => {
                let (mut first, mut last, mut width) = (0, 0, None);
                let mut is_hidden = false;
                attributes(element, |name, value| match name {
                    "min" => first = value.parse().unwrap_or(0),
                    "max" => last = value.parse().unwrap_or(0),
                    "width" => width = value.parse().ok().map(column_width),
                    "hidden" => is_hidden = is_on(value),
                    _ => {}
                })?;
                let last = last.min(MAX_COLUMNS);
                let width = if is_hidden { Some(0) } else { width };
                if let (Some(width), 1..) = (width, first)
                    && first <= last
                {
                    sheet.columns.push(first - 1, last - 1, width);
                }
                Ok(())
            }
            "mergeCell" => attributes(element, |name, value| {
                if name == "ref"
                    && let Some((a, b)) = area(value)
                    && a != b
                {
                    sheet.merged.push((a, b));
                }
            }),
            "sheetProtection" => attributes(element, |name, value| {
                if name == "sheet" {
                    sheet.is_protected = is_on(value);
                }
            }),
            _ => Ok(()),
        }
    }
}

impl Visitor for SheetReader<'_> {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        match name {
            "row" => {
                let mut row = Some(self.next.row);
                let (mut height, mut is_hidden) = (None, false);
                attributes(element, |name, value| match name {
                    "r" => row = value.parse::<u32>().ok().and_then(|r| r.checked_sub(1)),
                    "ht" => height = value.parse().ok().map(row_height),
                    "hidden" => is_hidden = is_on(value),
                    _ => {}
                })?;
                let row = row.ok_or(XlsxError::Malformed("a row has a wrong number"))?;
                let height = if is_hidden { Some(0) } else { height };
                if let Some(height) = height.filter(|_| row < MAX_ROWS) {
                    self.sheet.rows.push(row, row, height);
                }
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
                let (mut is_array, mut filled) = (false, None);
                attributes(element, |name, value| match name {
                    "t" => {
                        is_shared = value == "shared";
                        is_array = matches!(value, "array" | "dataTable");
                    }
                    "si" => group = value.parse().ok(),
                    "ref" => filled = area(value),
                    _ => {}
                })?;
                if is_array {
                    let filled = filled.unwrap_or((self.next, self.next));
                    self.sheet.arrays.push(filled);
                }
                self.group = group.filter(|_| is_shared);
                self.has_formula = true;
                self.reads = Some(Part::Formula);
            }
            _ => self.property(name, element)?,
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
                    Arc::make_mut(&mut self.sheet.formulas).insert(at, formula);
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

/// Reads an area such as `A1:B2`, or `A1` for a single cell.
fn area(name: &str) -> Option<(At, At)> {
    let (a, b) = name.split_once(':').unwrap_or((name, name));
    let (a, b) = (position(a)?, position(b)?);
    let is_valid =
        a.row <= b.row && a.column <= b.column && b.row < MAX_ROWS && b.column < MAX_COLUMNS;
    is_valid.then_some((a, b))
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

    pub fn workbook(cells: &str) -> Vec<u8> {
        sheet(&format!("<sheetData>{cells}</sheetData>"))
    }

    /// A workbook whose first sheet has this content.
    pub fn sheet(content: &str) -> Vec<u8> {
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
                        + &relation("rId3", "sharedStrings", "sharedStrings.xml")
                        + &relation("rId4", "calcChain", "calcChain.xml"),
                ),
            ),
            (
                "[Content_Types].xml",
                r#"<Types><Override PartName="/xl/calcChain.xml" ContentType="c"/></Types>"#.into(),
            ),
            (
                "xl/calcChain.xml",
                r#"<calcChain><c r="B3" i="7"/></calcChain>"#.into(),
            ),
            (
                "xl/worksheets/_rels/first.xml.rels",
                list(relation("rId1", "table", "../tables/table1.xml")),
            ),
            (
                "xl/tables/table1.xml",
                r#"<table ref="H5:I9" totalsRowCount="1"/>"#.into(),
            ),
            (
                "xl/workbook.xml",
                r#"<workbook><workbookPr date1904="1"/><sheets>
                <sheet name="A &amp; B" sheetId="7" r:id="rId2"/>
                <sheet name="둘째" sheetId="1" state="hidden" r:id="rId1"/></sheets></workbook>"#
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
                format!("<worksheet>{content}</worksheet>"),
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
    fn reads_sheet_properties() {
        let content = r#"<sheetViews><sheetView showGridLines="0">
            <pane xSplit="1" ySplit="3" state="frozen"/></sheetView></sheetViews>
            <sheetFormatPr defaultRowHeight="16.5"/>
            <cols><col min="2" max="3" width="15.7109375"/><col min="5" max="16384" hidden="1"/></cols>
            <sheetData><row r="2" ht="30"/><row r="4" hidden="1" ht="30"/></sheetData>
            <mergeCells><mergeCell ref="A1:C2"/><mergeCell ref="C2:A1"/><mergeCell ref="A1"/></mergeCells>"#;
        let book = read(sheet(content)).unwrap();
        let first = &book.sheets[0];
        assert_eq!((first.is_hidden, book.sheets[1].is_hidden), (false, true));
        assert_eq!((first.has_gridlines, first.frozen), (false, (3, 1)));
        let widths = [0, 1, 2, 3, 4, 16383].map(|i| first.columns.size(i));
        // 64 and 110 pixels.
        assert_eq!(widths, [960, 1650, 1650, 960, 0, 0]);
        let heights = [0, 1, 2, 3, 4].map(|i| first.rows.size(i));
        assert_eq!(heights, [330, 600, 330, 0, 330]);
        let at = |row, column| At { row, column };
        assert_eq!(first.merged, [(at(0, 0), at(1, 2))]);
    }

    #[test]
    fn cells_stored_elsewhere_are_locked() {
        let content = r#"<sheetData><row r="1"><c r="A1"><f t="array" ref="A1:A2">B1:B2</f><v>1</v></c></row></sheetData>"#;
        let book = read(sheet(content)).unwrap();
        let is_locked = |name| book.sheets[0].is_locked(position(name).unwrap());
        let locked = ["A1", "A2", "H5", "I5", "I9"].map(is_locked);
        assert_eq!(locked, [true; 5]);
        assert_eq!(["A3", "H6", "I8", "H10"].map(is_locked), [false; 4]);
        let book = read(sheet(r#"<sheetData/><sheetProtection sheet="1"/>"#)).unwrap();
        assert!(book.sheets[0].is_locked(At { row: 50, column: 0 }));
    }

    #[test]
    fn workbooks_are_told_apart_from_other_files() {
        assert!(is_workbook(workbook("")));
        assert!(!is_workbook(b"%PDF-1.7".to_vec()));
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("_rels/.rels", SimpleFileOptions::default())
            .unwrap();
        let relations = r#"<Relationships><Relationship Id="a" Type="x/officeDocument" Target="word/document.xml"/></Relationships>"#;
        zip.write_all(relations.as_bytes()).unwrap();
        assert!(!is_workbook(zip.finish().unwrap().into_inner()));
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
