//! Writes changed cells into the XML of the original, so that everything else stays as it was.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt::Write,
};

use model::grid::{At, Sheet, Value, Workbook};
use quick_xml::{
    Reader,
    escape::{escape, partial_escape},
    events::{BytesStart, Event},
};

use crate::{Result, Xlsx, XlsxError, area, attributes, position};

impl Xlsx {
    /// The original file with the cells of `book`, a later state of the workbook that was read.
    pub fn save(&mut self, book: &Workbook) -> Result<Vec<u8>> {
        let mut parts = BTreeMap::new();
        let mut has_new_formulas = false;
        let sheets = self.book.sheets.iter().zip(&book.sheets);
        for ((old, new), name) in sheets.zip(&self.parts) {
            if new.changed_since(old).is_empty() {
                continue;
            }
            has_new_formulas |= !new.formulas_changed_since(old).is_empty();
            let xml = self.package.part(name)?;
            parts.insert(name.clone(), Some(patched(&xml, old, new)?));
        }
        if has_new_formulas {
            self.drop_calculation_order(&mut parts)?;
        }
        // Saved results that are known to be wrong must not be taken for right ones.
        if !parts.is_empty() && !book.outdated.is_empty() {
            let xml = self.package.part(&self.main)?;
            parts.insert(self.main.clone(), Some(calculated_on_load(&xml)?));
        }
        Ok(self.package.patched(&parts)?)
    }

    /// Other apps build the list again, but do not open files where it names cells without formula.
    fn drop_calculation_order(
        &mut self,
        parts: &mut BTreeMap<String, Option<String>>,
    ) -> Result<()> {
        let Some(chain) = self.package.related(&self.main, "/calcChain")? else {
            return Ok(());
        };
        let (folder, name) = self.main.rsplit_once('/').unwrap_or(("", &self.main));
        let relations = format!("{folder}/_rels/{name}.rels");
        let relations = relations.trim_start_matches('/').to_owned();
        let xml = self.package.part(&relations)?;
        let kept = without(&xml, "Relationship", |name, value| {
            name == "Type" && value.ends_with("/calcChain")
        })?;
        parts.insert(relations, Some(kept));
        let types = "[Content_Types].xml";
        let xml = self.package.part(types)?;
        let kept = without(&xml, "Override", |name, value| {
            name == "PartName" && value.trim_start_matches('/').eq_ignore_ascii_case(&chain)
        })?;
        parts.insert(types.into(), Some(kept));
        parts.insert(chain, None);
        Ok(())
    }
}

/// Leaves out the elements called `element` that have a matching attribute.
fn without(xml: &str, element: &str, matches: impl Fn(&str, &str) -> bool) -> Result<String> {
    let xml = without_mark(xml);
    let mut reader = Reader::from_str(xml);
    let mut out = String::with_capacity(xml.len());
    loop {
        let from = reader.buffer_position() as usize;
        let event = reader.read_event()?;
        if let Event::Start(e) | Event::Empty(e) = &event
            && e.local_name().into_inner() == element
        {
            let mut is_match = false;
            attributes(e, |name, value| is_match |= matches(name, value))?;
            if is_match {
                if matches!(event, Event::Start(_)) {
                    reader.read_to_end(e.name())?;
                }
                continue;
            }
        }
        if matches!(event, Event::Eof) {
            return Ok(out);
        }
        out += &xml[from..reader.buffer_position() as usize];
    }
}

/// Tells other apps to calculate everything when they open the workbook.
fn calculated_on_load(xml: &str) -> Result<String> {
    let xml = without_mark(xml);
    let on = [("fullCalcOnLoad", Some("1"))];
    let mut reader = Reader::from_str(xml);
    // Where the element belongs when there is none.
    let mut place = None;
    loop {
        let from = reader.buffer_position() as usize;
        let event = reader.read_event()?;
        let (e, is_empty) = match &event {
            Event::Start(e) => (e, false),
            Event::Empty(e) => (e, true),
            Event::Eof => break,
            _ => continue,
        };
        let name = e.local_name();
        match name.into_inner() {
            "calcPr" => {
                let to = reader.buffer_position() as usize;
                let tag = tag(e, &on, is_empty)?;
                return Ok(format!("{}{tag}{}", &xml[..from], &xml[to..]));
            }
            "sheets" | "functionGroups" | "externalReferences" | "definedNames" => {
                if !is_empty {
                    reader.read_to_end(e.name())?;
                }
                place = Some((reader.buffer_position() as usize, prefix(e)));
            }
            _ => {}
        }
    }
    let (at, prefix) = place.ok_or(XlsxError::Malformed("the workbook has no sheets"))?;
    let (before, after) = xml.split_at(at);
    Ok(format!(
        "{before}<{prefix}calcPr fullCalcOnLoad=\"1\"/>{after}"
    ))
}

fn without_mark(xml: &str) -> &str {
    xml.strip_prefix('\u{feff}').unwrap_or(xml)
}

/// The namespace prefix with its colon, or nothing.
fn prefix(element: &BytesStart) -> String {
    let name = element.name().into_inner().to_owned();
    name.rfind(':')
        .map_or(String::new(), |i| name[..=i].to_owned())
}

/// The tag with some attributes set, or left out for `None`.
fn tag(element: &BytesStart, changes: &[(&str, Option<&str>)], is_empty: bool) -> Result<String> {
    let mut out = format!("<{}", element.name().into_inner());
    let mut add = |name: &str, value: &str| {
        let _ = write!(out, " {name}=\"{}\"", escape(value));
    };
    attributes(element, |name, value| {
        if changes.iter().all(|(changed, _)| *changed != name) {
            add(name, value);
        }
    })?;
    for (name, value) in changes {
        if let Some(value) = value {
            add(name, value);
        }
    }
    Ok(out + if is_empty { "/>" } else { ">" })
}

/// The formula of a cell as the file has it.
#[derive(Default)]
struct Source<'a> {
    xml: Option<&'a str>,
    group: Option<String>,
    /// Marks formulas that fill cells on their own.
    meta: Option<String>,
}

struct Patch<'a> {
    new: &'a Sheet,
    /// Changed cells that are not written yet.
    open: BTreeSet<At>,
    formulas: HashSet<At>,
    /// Groups of cells that lost the formula they share.
    broken: HashSet<String>,
    prefix: String,
    out: String,
}

impl Patch<'_> {
    /// Writes a cell. Without `source` its formula is written anew.
    fn cell(&mut self, at: At, source: &Source) -> Result<()> {
        let p = &self.prefix;
        let out = &mut self.out;
        let cell = self.new.cell(at);
        let _ = write!(out, "<{p}c r=\"{at}\"");
        if let Some(style) = cell.map(|c| c.style).filter(|s| *s != 0) {
            let _ = write!(out, " s=\"{style}\"");
        }
        let formula = match (source.xml, self.new.formulas.get(&at)) {
            (Some(xml), _) => {
                if let Some(meta) = &source.meta {
                    let _ = write!(out, " cm=\"{}\"", escape(meta.as_str()));
                }
                xml.to_owned()
            }
            (None, Some(formula)) => {
                let text = formula.written();
                if text.chars().any(|c| !is_allowed(c)) {
                    return Err(XlsxError::Malformed("a formula has a control character"));
                }
                format!("<{p}f>{}</{p}f>", partial_escape(&*text))
            }
            (None, None) => String::new(),
        };
        let (kind, value) = match cell.map_or(&Value::Empty, |c| &c.value) {
            Value::Empty => ("", String::new()),
            Value::Number(n) if *n == 0. || (1e-5..1e15).contains(&n.abs()) => ("", n.to_string()),
            Value::Number(n) => ("", format!("{n:E}")),
            Value::Bool(b) => ("b", u8::from(*b).to_string()),
            Value::Error(error) => ("e", error.to_string()),
            Value::Text(text) if !formula.is_empty() => ("str", written(text)),
            // shortcut: new text is stored in its cell, add it to the shared strings when files with much new text get large
            Value::Text(text) => ("inlineStr", written(text)),
        };
        if !kind.is_empty() {
            let _ = write!(out, " t=\"{kind}\"");
        }
        let value = match kind {
            "inlineStr" => {
                format!("<{p}is><{p}t xml:space=\"preserve\">{value}</{p}t></{p}is>")
            }
            "str" => format!("<{p}v xml:space=\"preserve\">{value}</{p}v>"),
            _ if value.is_empty() => value,
            _ => format!("<{p}v>{value}</{p}v>"),
        };
        if formula.is_empty() && value.is_empty() {
            *out += "/>";
        } else {
            let _ = write!(out, ">{formula}{value}</{p}c>");
        }
        Ok(())
    }

    /// Writes the changed cells before `end` that the file does not have, within an open row.
    fn cells_before(&mut self, end: At) -> Result<()> {
        while let Some(at) = self.open.first().copied().filter(|at| *at < end) {
            self.open.pop_first();
            self.cell(at, &Source::default())?;
        }
        Ok(())
    }

    /// Writes the changed cells in rows before `end` that the file does not have.
    fn rows_before(&mut self, end: u32) -> Result<()> {
        while let Some(row) = self.open.first().map(|at| at.row).filter(|r| *r < end) {
            let _ = write!(self.out, "<{}row r=\"{}\">", self.prefix, row + 1);
            self.cells_before(start_of(row + 1))?;
            let _ = write!(self.out, "</{}row>", self.prefix);
        }
        Ok(())
    }

    fn has_row(&self, row: u32) -> bool {
        self.open.first().is_some_and(|at| at.row == row)
    }
}

fn start_of(row: u32) -> At {
    At { row, column: 0 }
}

/// The XML of a sheet with the cells of `new` where they are not those of `old`.
fn patched(xml: &str, old: &Sheet, new: &Sheet) -> Result<String> {
    let xml = without_mark(xml);
    let mut patch = Patch {
        new,
        open: new.changed_since(old),
        formulas: new.formulas_changed_since(old).into_iter().collect(),
        broken: HashSet::new(),
        prefix: String::new(),
        out: String::with_capacity(xml.len() + 1024),
    };
    let mut reader = Reader::from_str(xml);
    let mut is_in_data = false;
    // The first place where the next cell may be.
    let mut next = start_of(0);
    loop {
        let from = reader.buffer_position() as usize;
        let event = reader.read_event()?;
        let to = reader.buffer_position() as usize;
        let source = &xml[from..to];
        let is_empty = matches!(event, Event::Empty(_));
        match &event {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => match e.local_name().into_inner() {
                "dimension" => patch.out += &dimension(e, &patch.open, is_empty)?,
                "sheetData" => {
                    patch.prefix = prefix(e);
                    if is_empty {
                        patch.out += &tag(e, &[], false)?;
                        patch.rows_before(u32::MAX)?;
                        let _ = write!(patch.out, "</{}>", e.name().into_inner());
                    } else {
                        is_in_data = true;
                        patch.out += source;
                    }
                }
                "row" if is_in_data => {
                    let mut row = Some(next.row);
                    attributes(e, |name, value| {
                        if name == "r" {
                            row = value.parse::<u32>().ok().and_then(|r| r.checked_sub(1));
                        }
                    })?;
                    let row = row.filter(|row| *row >= next.row).ok_or(UNORDERED)?;
                    patch.rows_before(row)?;
                    next = start_of(row);
                    let number = (row + 1).to_string();
                    let mut changes = vec![("r", Some(number.as_str()))];
                    let is_changed = patch.has_row(row);
                    if is_changed {
                        // Names the columns in use, which may be others now.
                        changes.push(("spans", None));
                    }
                    patch.out += &tag(e, &changes, is_empty && !is_changed)?;
                    if is_empty {
                        if is_changed {
                            patch.cells_before(start_of(row + 1))?;
                            let _ = write!(patch.out, "</{}>", e.name().into_inner());
                        }
                        next.row += 1;
                    }
                }
                "c" if is_in_data => {
                    let mut at = Some(next);
                    let mut found = Source::default();
                    attributes(e, |name, value| match name {
                        "r" => at = position(value),
                        "cm" => found.meta = Some(value.into()),
                        _ => {}
                    })?;
                    let at = at
                        .filter(|at| at.row == next.row && at.column >= next.column)
                        .ok_or(UNORDERED)?;
                    patch.cells_before(at)?;
                    next.column = at.column + 1;
                    let mut is_first = false;
                    if !is_empty {
                        is_first = formula(xml, &mut reader, &mut found)?;
                    }
                    let is_changed = patch.open.remove(&at);
                    let has_new_formula = patch.formulas.contains(&at);
                    if let Some(group) = found.group.as_ref().filter(|_| is_first) {
                        if has_new_formula {
                            patch.broken.insert(group.clone());
                        } else {
                            patch.broken.remove(group);
                        }
                    }
                    let is_broken = found
                        .group
                        .as_ref()
                        .is_some_and(|group| patch.broken.contains(group));
                    if is_changed || is_broken {
                        if has_new_formula || is_broken {
                            found = Source::default();
                        }
                        patch.cell(at, &found)?;
                    } else {
                        let name = at.to_string();
                        patch.out += &tag(e, &[("r", Some(name.as_str()))], is_empty)?;
                        patch.out += &xml[to..reader.buffer_position() as usize];
                    }
                }
                _ => patch.out += source,
            },
            Event::End(e) if is_in_data => {
                match e.local_name().into_inner() {
                    "row" => {
                        patch.cells_before(start_of(next.row + 1))?;
                        next = start_of(next.row + 1);
                    }
                    "sheetData" => {
                        patch.rows_before(u32::MAX)?;
                        is_in_data = false;
                    }
                    _ => {}
                }
                patch.out += source;
            }
            _ => patch.out += source,
        }
    }
    if !patch.open.is_empty() {
        return Err(XlsxError::Malformed("a sheet has no place for cells"));
    }
    Ok(patch.out)
}

const UNORDERED: XlsxError = XlsxError::Malformed("the cells of a sheet are not in order");

/// Reads to the end of a cell. Returns whether its formula is the first of a group.
fn formula<'a>(
    xml: &'a str,
    reader: &mut Reader<&'a [u8]>,
    found: &mut Source<'a>,
) -> Result<bool> {
    let mut is_first = false;
    let mut depth = 0;
    loop {
        let from = reader.buffer_position() as usize;
        let event = reader.read_event()?;
        match &event {
            Event::Start(e) | Event::Empty(e) if e.local_name().into_inner() == "f" => {
                let (mut is_shared, mut group) = (false, None);
                attributes(e, |name, value| match name {
                    "t" => is_shared = value == "shared",
                    "si" => group = Some(value.to_owned()),
                    _ => {}
                })?;
                found.group = group.filter(|_| is_shared);
                if matches!(event, Event::Start(_)) {
                    let content = reader.read_to_end(e.name())?;
                    is_first = !content.is_empty();
                }
                found.xml = Some(&xml[from..reader.buffer_position() as usize]);
            }
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => return Ok(is_first),
            Event::End(_) => depth -= 1,
            Event::Eof => return Err(XlsxError::Malformed("unexpected end of XML")),
            _ => {}
        }
    }
}

/// The area in use, made large enough for the changed cells.
fn dimension(element: &BytesStart, changed: &BTreeSet<At>, is_empty: bool) -> Result<String> {
    let mut used = None;
    attributes(element, |name, value| {
        if name == "ref" {
            used = area(value);
        }
    })?;
    let Some((mut first, mut last)) = used else {
        return tag(element, &[], is_empty);
    };
    for at in changed {
        first.row = first.row.min(at.row);
        first.column = first.column.min(at.column);
        last.row = last.row.max(at.row);
        last.column = last.column.max(at.column);
    }
    let used = if first == last {
        first.to_string()
    } else {
        format!("{first}:{last}")
    };
    tag(element, &[("ref", Some(used.as_str()))], is_empty)
}

/// Whether XML can store the character and gives it back as it was.
fn is_allowed(c: char) -> bool {
    matches!(c, '\t' | '\n' | ' '..) && !matches!(c, '\u{fffe}' | '\u{ffff}')
}

/// The reverse of `unescaped`, and safe within an element.
fn written(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        let is_code = || {
            let code = text.as_bytes().get(i + 1..i + 7);
            code.is_some_and(|code| {
                code[0] == b'x' && code[1..5].iter().all(u8::is_ascii_hexdigit) && code[5] == b'_'
            })
        };
        if !is_allowed(c) || (c == '_' && is_code()) {
            let _ = write!(out, "_x{:04X}_", u32::from(c));
        } else {
            out.push(c);
        }
    }
    partial_escape(out.as_str()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        tests::{sheet, workbook},
        unescaped,
    };
    use codec_opc::Package;
    use model::grid::{Cell, Formula};
    use std::sync::Arc;

    fn at(name: &str) -> At {
        position(name).unwrap()
    }

    fn set(book: &mut Workbook, name: &str, value: Value) {
        let sheet = &mut book.sheets[0];
        let style = sheet.cell(at(name)).map_or(0, |c| c.style);
        sheet.set(at(name), Cell { value, style });
    }

    fn set_formula(book: &mut Workbook, name: &str, text: Option<&str>) {
        let formulas = Arc::make_mut(&mut book.sheets[0].formulas);
        match text {
            Some(text) => {
                let (text, offset) = (text.into(), (0, 0));
                formulas.insert(at(name), Formula { text, offset });
            }
            None => {
                formulas.remove(&at(name));
            }
        }
    }

    fn part(bytes: Vec<u8>, name: &str) -> String {
        Package::open(bytes).unwrap().part(name).unwrap()
    }

    const SHEET: &str = "xl/worksheets/first.xml";

    #[test]
    fn only_changed_cells_are_written() {
        let bytes = sheet(
            r#"<dimension ref="A1:B3"/><sheetData><row r="1" spans="1:2" ht="30"><c r="A1" s="4"><v>1</v></c><c r="B1" t="s"><v>0</v></c></row><row r="3"><c r="B3" s="2"><f>A1*2</f><v>2</v></c></row></sheetData><pageMargins left="1"/>"#,
        );
        let mut file = Xlsx::open(bytes.clone()).unwrap();
        let mut book = Workbook::clone(file.book());
        assert_eq!(file.save(&book).unwrap(), bytes);
        set(&mut book, "A1", Value::Number(5.));
        set(&mut book, "B3", Value::Number(10.));
        set(&mut book, "C1", Value::Text(" <한> ".into()));
        set(&mut book, "A2", Value::Bool(true));
        set(&mut book, "D9", Value::Number(1e20));
        let saved = file.save(&book).unwrap();
        assert_eq!(
            part(saved.clone(), SHEET),
            r#"<worksheet><dimension ref="A1:D9"/><sheetData><row ht="30" r="1"><c r="A1" s="4"><v>5</v></c><c t="s" r="B1"><v>0</v></c><c r="C1" t="inlineStr"><is><t xml:space="preserve"> &lt;한&gt; </t></is></c></row><row r="2"><c r="A2" t="b"><v>1</v></c></row><row r="3"><c r="B3" s="2"><f>A1*2</f><v>10</v></c></row><row r="9"><c r="D9"><v>1E20</v></c></row></sheetData><pageMargins left="1"/></worksheet>"#
        );
        // Formulas are the same, so the order to calculate them is too.
        assert!(part(saved.clone(), "xl/calcChain.xml").contains("B3"));
        let again = Xlsx::open(saved).unwrap();
        assert!(
            again.book().sheets[0]
                .changed_since(&book.sheets[0])
                .is_empty()
        );
    }

    #[test]
    fn shared_formulas_survive_without_their_first_cell() {
        let bytes = workbook(
            r#"<row><c><v>1</v></c><c><f t="shared" ref="B1:B3" si="0">A1*2</f><v>2</v></c></row><row><c><v>2</v></c><c><f t="shared" si="0"/><v>4</v></c></row><row><c/><c><f t="shared" si="0"/><v>0</v></c></row>"#,
        );
        let mut file = Xlsx::open(bytes).unwrap();
        let mut book = Workbook::clone(file.book());
        set(&mut book, "B1", Value::Text("x".into()));
        set_formula(&mut book, "B1", None);
        set(&mut book, "C2", Value::Text("y".into()));
        set_formula(&mut book, "C2", Some("\"y\"&\"\""));
        let saved = file.save(&book).unwrap();
        let xml = part(saved.clone(), SHEET);
        assert!(
            xml.contains(r#"<c r="B2"><f>A2*2</f><v>4</v></c>"#),
            "{xml}"
        );
        assert!(
            xml.contains(r#"<c r="B3"><f>A3*2</f><v>0</v></c>"#),
            "{xml}"
        );
        assert!(!part(saved.clone(), "xl/_rels/workbook.xml.rels").contains("calcChain"));
        assert!(!part(saved.clone(), "[Content_Types].xml").contains("calcChain"));
        let mut package = Package::open(saved.clone()).unwrap();
        assert!(package.part("xl/calcChain.xml").is_err());
        let again = Xlsx::open(saved).unwrap();
        let sheet = &again.book().sheets[0];
        assert_eq!(sheet.value(at("B1")), Value::Text("x".into()));
        assert_eq!(sheet.formulas[&at("B3")].written(), "A3*2");
        assert_eq!(sheet.value(at("C2")), Value::Text("y".into()));
    }

    #[test]
    fn outdated_results_are_calculated_by_the_next_app() {
        let mut file = Xlsx::open(sheet("<sheetData/>")).unwrap();
        let mut book = Workbook::clone(file.book());
        set(&mut book, "B2", Value::Number(1.));
        let place = model::grid::Place {
            sheet: 0,
            at: at("A1"),
        };
        book.outdated.insert(place);
        let saved = file.save(&book).unwrap();
        let main = part(saved.clone(), "xl/workbook.xml");
        assert!(main.contains(r#"</sheets><calcPr fullCalcOnLoad="1"/></workbook>"#));
        assert!(part(saved, SHEET).contains(r#"<sheetData><row r="2"><c r="B2">"#));
        let set = calculated_on_load(r#"<x:w><x:sheets/><x:calcPr calcId="1"/></x:w>"#).unwrap();
        assert!(set.contains(r#"<x:calcPr calcId="1" fullCalcOnLoad="1"/>"#));
    }

    #[test]
    fn unordered_cells_are_not_guessed() {
        let bytes = workbook(r#"<row r="2"><c r="A2"><v>1</v></c></row><row r="1"/>"#);
        let mut file = Xlsx::open(bytes).unwrap();
        let mut book = Workbook::clone(file.book());
        set(&mut book, "A1", Value::Number(1.));
        assert!(file.save(&book).is_err());
    }

    #[test]
    fn written_text_is_read_back() {
        for text in ["a\r\nb\u{1}", "_x000D_", "_x00_x000A_", "한_x", "\u{ffff}"] {
            assert_eq!(unescaped(&written(text)), text);
        }
        assert_eq!(written("a<b&c"), "a&lt;b&amp;c");
    }
}
