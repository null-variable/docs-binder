//! DOCX reader and patch writer. Saving rewrites only the paragraphs that changed.

mod numbering;
mod styles;

use std::{collections::BTreeMap, ops::Range, sync::Arc};

use codec_opc::{
    OpcError, Package,
    xml::{self, Element, XmlError},
};
use model::{
    Block, Cell, CharFormat, Document, Field, Float, Image, Inline, ListItem, NodeId, OpaqueKind,
    Origin, Paragraph, ParagraphFormat, Row, RunFormat, Running, Section, Spot, Table, Wrap,
};
use numbering::{ListPlace, Numbering};
use quick_xml::escape::partial_escape;
use styles::{Place, StyleSheet, TableDesign, TableFormat, Theme};

#[derive(Debug, thiserror::Error)]
pub enum DocxError {
    #[error(transparent)]
    Package(#[from] OpcError),
    #[error(transparent)]
    Xml(#[from] XmlError),
    #[error("invalid document: {0}")]
    Malformed(&'static str),
    #[error("text contains the character U+{0:04X}, which XML cannot store")]
    InvalidCharacter(u32),
}

/// An opened file: the original package plus what is needed to patch it.
pub struct Docx {
    package: Package,
    part: String,
    xml: String,
    original: Document,
    /// Whether the styles could be read, so that inherited formatting is known.
    styles_known: bool,
}

impl Docx {
    pub fn open(bytes: Vec<u8>) -> Result<Self, DocxError> {
        let mut package = Package::open(bytes)?;
        let part = package.main_part()?;
        let xml = package.part(&part)?;
        // Styles only affect display and are saved untouched, so broken ones must not block opening.
        let theme = read_theme(&mut package, &part).unwrap_or_default();
        let numbering = read_numbering(&mut package, &part, &theme).unwrap_or_default();
        let sheet = read_styles(&mut package, &part, theme.clone(), &numbering);
        let styles_known = sheet.is_ok();
        let mut sheet = sheet.unwrap_or_else(|_| StyleSheet::new(theme));
        (
            sheet.styles.default_tab,
            sheet.styles.adds_spaces,
            sheet.has_even,
        ) = read_settings(&mut package, &part).unwrap_or_default();
        read_running(&mut package, &part, &mut sheet, &numbering);
        let images = read_images(&mut package, &part).unwrap_or_default();
        let original = read(&xml, sheet, numbering, images)?;
        Ok(Self {
            package,
            part,
            xml,
            original,
            styles_known,
        })
    }

    pub fn document(&self) -> &Document {
        &self.original
    }

    /// Returns the file with the text edits of `document` applied.
    pub fn save(&self, document: &Document) -> Result<Vec<u8>, DocxError> {
        let mut current: BTreeMap<usize, Vec<&Paragraph>> = BTreeMap::new();
        for p in document.paragraphs() {
            current.entry(p.source.start).or_default().push(p);
        }
        let root = xml::parse(&self.xml)?;
        let mut runs = Vec::new();
        collect_runs(&root, &format!("{}r", split(root.name).0), &mut runs);

        let mut out = String::with_capacity(self.xml.len());
        let mut copied = 0;
        for original in self.original.paragraphs() {
            // None are left when it was merged, several when it was split.
            let now = current.remove(&original.source.start).unwrap_or_default();
            if now == [original] {
                continue;
            }
            out.push_str(&self.xml[copied..original.source.start]);
            for (i, p) in now.into_iter().enumerate() {
                let inherited = self.inherited(document, p);
                write_paragraph(&self.xml, &runs, p, inherited, i > 0, &mut out)?;
            }
            copied = original.source.end;
        }
        if copied == 0 {
            return Ok(self.package.patched(&BTreeMap::new())?);
        }
        out.push_str(&self.xml[copied..]);
        Ok(self
            .package
            .patched(&BTreeMap::from([(self.part.clone(), Some(out))]))?)
    }
}

impl Docx {
    /// The format text of the paragraph has by itself, or `None` when that is not known.
    fn inherited(&self, document: &Document, p: &Paragraph) -> Option<CharFormat> {
        let styles = &document.styles;
        let style = p.style.as_ref();
        let found = style.is_none_or(|s| styles.paragraphs.contains_key(s));
        (self.styles_known && found).then(|| styles.resolve(p, &RunFormat::default()))
    }
}

/// Splits `w:p` into prefix (with colon) and local name.
fn split(name: &str) -> (&str, &str) {
    name.split_at(name.find(':').map_or(0, |i| i + 1))
}

fn read_styles(
    package: &mut Package,
    part: &str,
    theme: Theme,
    numbering: &Numbering,
) -> Result<StyleSheet, DocxError> {
    match package.related(part, "/styles")? {
        Some(name) => StyleSheet::read(&package.part(&name)?, theme, numbering),
        None => Ok(StyleSheet::new(theme)),
    }
}

fn read_numbering(
    package: &mut Package,
    part: &str,
    theme: &Theme,
) -> Result<Numbering, DocxError> {
    match package.related(part, "/numbering")? {
        Some(name) => Numbering::read(&package.part(&name)?, theme),
        None => Ok(Numbering::default()),
    }
}

/// Reads the headers and footers. They only affect display, so broken ones are left out.
fn read_running(package: &mut Package, part: &str, sheet: &mut StyleSheet, numbering: &Numbering) {
    let plain = sheet.clone();
    for relation in package.relations(part).unwrap_or_default() {
        if !relation.is("/header") && !relation.is("/footer") {
            continue;
        }
        let Ok(xml) = package.part(&relation.target) else {
            continue;
        };
        let images = read_images(package, &relation.target).unwrap_or_default();
        let place = sheet.styles.running.len();
        // Keeps the ids apart from those of the text and of each other.
        let first_id = (place as u64 + 1) << 32;
        let read = read_part(&xml, plain.clone(), numbering.clone(), images, first_id);
        if let Ok(document) = read {
            sheet.styles.running.push(Arc::new(document));
            sheet.running.insert(relation.id, place);
        }
    }
}

/// Distance between tab stops, whether spaces between paragraphs add up, and whether even pages have
/// their own headers.
fn read_settings(
    package: &mut Package,
    part: &str,
) -> Result<(Option<u32>, bool, bool), DocxError> {
    let Some(name) = package.related(part, "/settings")? else {
        return Ok((None, false, false));
    };
    let xml = package.part(&name)?;
    let root = xml::parse(&xml)?;
    let w = split(root.name).0;
    let value = |e: &Element| e.attr(&xml, &format!("{w}val"));
    let tab = root.child(&format!("{w}defaultTabStop"));
    let tab = tab.map(value).transpose()?.flatten();
    let is_on = |e: Option<&Element>| -> Result<bool, DocxError> {
        match e {
            Some(e) => Ok(value(e)?.is_none_or(|v| styles::is_on(&v))),
            None => Ok(false),
        }
    };
    let compat = root.child(&format!("{w}compat"));
    let adds = compat.and_then(|e| e.child(&format!("{w}doNotUseHTMLParagraphAutoSpacing")));
    let even = root.child(&format!("{w}evenAndOddHeaders"));
    Ok((tab.and_then(|v| v.parse().ok()), is_on(adds)?, is_on(even)?))
}

fn read_theme(package: &mut Package, part: &str) -> Result<Theme, DocxError> {
    match package.related(part, "/theme")? {
        Some(name) => Theme::read(&package.part(&name)?),
        None => Ok(Theme::default()),
    }
}

/// The first child with this name, whatever its prefix.
fn part<'a, 'b>(e: &'b Element<'a>, name: &str) -> Option<&'b Element<'a>> {
    e.children.iter().find(|c| split(c.name).1 == name)
}

/// Image files by the id of their relationship.
type Images = BTreeMap<String, Arc<[u8]>>;

/// EMU in a twip.
const EMU: u32 = 635;

fn read_images(package: &mut Package, part: &str) -> Result<Images, DocxError> {
    let relations = package.relations(part)?.into_iter();
    let images = relations.filter(|r| r.is("/image"));
    // A missing file only leaves its image blank.
    let read = |r: codec_opc::Relation| Some((r.id, package.bytes(&r.target).ok()?.into()));
    Ok(images.filter_map(read).collect())
}

fn read(
    xml: &str,
    sheet: StyleSheet,
    numbering: Numbering,
    images: Images,
) -> Result<Document, DocxError> {
    read_part(xml, sheet, numbering, images, 0)
}

/// Reads the text of a document, a header or a footer. Its ids follow `first_id`.
fn read_part(
    xml: &str,
    sheet: StyleSheet,
    numbering: Numbering,
    images: Images,
    first_id: u64,
) -> Result<Document, DocxError> {
    let root = xml::parse(xml)?;
    let (prefix, local) = split(root.name);
    let body = match local {
        "document" => root
            .child(&format!("{prefix}body"))
            .ok_or(DocxError::Malformed("document has no body"))?,
        "hdr" | "ftr" => &root,
        _ => return Err(DocxError::Malformed("not a word processing document")),
    };
    let mut reader = BlockReader {
        xml,
        w: prefix,
        next_id: first_id,
        around: None,
        sheet,
        numbering,
        images,
        running: Default::default(),
        fields: Vec::new(),
    };
    let blocks = reader.blocks(body)?;
    // Comes after the other sections, whose headers it may go on with.
    if let Some(section) = body.child(&format!("{prefix}sectPr")) {
        reader.sheet.styles.last_section = reader.section(section)?;
    }
    reader.sheet.styles.lists = reader.numbering.lists;
    Ok(Document {
        version: 0,
        blocks,
        styles: Arc::new(reader.sheet.styles),
    })
}

struct BlockReader<'a> {
    xml: &'a str,
    /// Prefix of the WordprocessingML namespace, including the colon.
    w: &'a str,
    next_id: u64,
    sheet: StyleSheet,
    numbering: Numbering,
    images: Images,
    /// The format of the cell around.
    around: Option<TableFormat>,
    /// The headers and footers of the section before.
    running: [Running; 2],
    /// Start and instruction of the fields that are open.
    fields: Vec<(usize, String)>,
}

/// The field with this instruction, if it is one that changes with the page.
// shortcut: a number format in the field itself, such as `\* roman`, is not read, add it when a document uses it
fn field(instruction: &str) -> Option<Field> {
    let name = instruction.split_whitespace().next()?;
    match name.to_ascii_uppercase().as_str() {
        "PAGE" => Some(Field::Page(None)),
        "NUMPAGES" => Some(Field::PageCount),
        _ => None,
    }
}

impl<'a> BlockReader<'a> {
    fn id(&mut self) -> NodeId {
        self.next_id += 1;
        NodeId(self.next_id)
    }

    fn local<'e>(&self, element: &Element<'e>) -> &'e str {
        element.name.strip_prefix(self.w).unwrap_or("")
    }

    /// Page setup. Headers and footers that it does not name are those of the section before.
    fn section(&mut self, properties: &Element) -> Result<Section, DocxError> {
        let mut section = styles::section(self.xml, self.w, properties)?;
        for e in &properties.children {
            let running = match self.local(e) {
                "headerReference" => &mut self.running[0],
                "footerReference" => &mut self.running[1],
                _ => continue,
            };
            let id = e.attr(self.xml, "r:id")?;
            let place = id.and_then(|id| self.sheet.running.get(&*id).copied());
            let kind = e.attr(self.xml, &format!("{}type", self.w))?;
            match kind.as_deref() {
                Some("first") => running.first = place,
                Some("even") => running.even = place,
                _ => running.odd = place,
            }
        }
        let has_even = self.sheet.has_even;
        [section.headers, section.footers] = self.running.map(|running| Running {
            even: if has_even { running.even } else { running.odd },
            ..running
        });
        Ok(section)
    }

    /// Children with one of the `names` and the content start of their direct parent, looking
    /// through wrappers such as content controls.
    fn find<'e, 'x>(
        &self,
        parent: &'e Element<'x>,
        names: &[&str],
        out: &mut Vec<(usize, &'e Element<'x>)>,
    ) {
        for child in &parent.children {
            let local = self.local(child);
            if names.contains(&local) {
                out.push((parent.content.start, child));
            } else if matches!(local, "sdt" | "sdtContent" | "customXml" | "ins" | "moveTo") {
                self.find(child, names, out);
            }
        }
    }

    fn blocks(&mut self, parent: &Element) -> Result<Vec<Arc<Block>>, DocxError> {
        let mut found = Vec::new();
        self.find(parent, &["p", "tbl"], &mut found);
        found
            .into_iter()
            .map(|(parent, e)| {
                Ok(Arc::new(if self.local(e) == "p" {
                    Block::Paragraph(self.paragraph(e, parent)?)
                } else {
                    Block::Table(self.table(e)?)
                }))
            })
            .collect()
    }

    fn table(&mut self, element: &Element) -> Result<Table, DocxError> {
        let id = self.id();
        let mut rows = Vec::new();
        let mut found = Vec::new();
        self.find(element, &["tr"], &mut found);
        let design = match element.child(&format!("{}tblPr", self.w)) {
            Some(properties) => self.sheet.table(self.xml, self.w, properties)?,
            None => TableDesign::default(),
        };
        let count = found.len();
        for (r, (_, row)) in found.into_iter().enumerate() {
            let mut places = Vec::new();
            self.find(row, &["tc"], &mut places);
            let last = places.len();
            let mut cells: Vec<Cell> = Vec::new();
            let mut column = 0;
            for (c, (_, cell)) in places.into_iter().enumerate() {
                let place = Place {
                    row: r,
                    column,
                    span: 1,
                    is_last_row: r + 1 == count,
                    is_last_column: c + 1 == last,
                };
                let cell = self.cell(cell, &design, place)?;
                column += cell.span;
                cells.push(cell);
            }
            let properties = row.child(&format!("{}trPr", self.w));
            let is_on = |name: &str| -> Result<bool, DocxError> {
                let Some(e) = properties.and_then(|p| p.child(&format!("{}{name}", self.w))) else {
                    return Ok(false);
                };
                let value = e.attr(self.xml, &format!("{}val", self.w))?;
                Ok(styles::is_on(value.as_deref().unwrap_or("1")))
            };
            // shortcut: rows of an exact height grow with their text, cut the text off when a document shows it
            let height = properties.and_then(|p| p.child(&format!("{}trHeight", self.w)));
            let value = |name: &str| -> Result<Option<String>, DocxError> {
                let value = height.map(|e| e.attr(self.xml, &format!("{}{name}", self.w)));
                Ok(value.transpose()?.flatten())
            };
            let is_exact = value("hRule")?.as_deref() == Some("exact");
            let height = value("val")?.and_then(|v| v.parse::<u32>().ok());
            // The file leaves out the margins and half of the borders, as LibreOffice reads it.
            let around = |c: &Cell| {
                let width = |b: Option<model::Border>| b.map_or(0, |b| b.width);
                let borders = (width(c.borders.top) + width(c.borders.bottom)) / 10;
                let margins = c.margins.top + c.margins.bottom;
                borders + if is_exact { 0 } else { margins }
            };
            let more = cells.iter().map(around).max().unwrap_or(0);
            let height = height.filter(|h| *h > 0).map_or(0, |h| h.min(31680) + more);
            rows.push(Row {
                cells,
                is_header: is_on("tblHeader")?,
                keep_whole: is_on("cantSplit")?,
                height,
            });
        }
        let mut columns = Vec::new();
        if let Some(grid) = element.child(&format!("{}tblGrid", self.w)) {
            for column in &grid.children {
                if self.local(column) == "gridCol" {
                    let width = column.attr(self.xml, &format!("{}w", self.w))?;
                    let width = width.and_then(|v| v.parse::<u32>().ok());
                    columns.push(width.unwrap_or(0).min(31680));
                }
            }
        }
        Ok(Table { id, columns, rows })
    }

    fn cell(
        &mut self,
        element: &Element,
        design: &TableDesign,
        place: Place,
    ) -> Result<Cell, DocxError> {
        let properties = element.child(&format!("{}tcPr", self.w));
        let value = |name: &str| -> Result<Option<Option<String>>, DocxError> {
            let e = properties.and_then(|p| p.child(&format!("{}{name}", self.w)));
            Ok(e.map(|e| e.attr(self.xml, &format!("{}val", self.w)))
                .transpose()?)
        };
        // Word allows at most 63 columns.
        let span = value("gridSpan")?.flatten().and_then(|v| v.parse().ok());
        let span = span.unwrap_or(1).clamp(1, 63);
        let merge = value("vMerge")?;
        let own = match properties {
            Some(properties) => TableFormat::read(self.xml, self.w, properties)?,
            None => TableFormat::default(),
        };
        let format = design.cell(own, Place { span, ..place });
        let (borders, margins, fill) = format.shown();
        let align = format.align.unwrap_or_default();
        let around = self.around.replace(format);
        let blocks = self.blocks(element)?;
        self.around = around;
        Ok(Cell {
            span,
            continues: merge.is_some_and(|v| v.as_deref() != Some("restart")),
            blocks,
            align,
            margins,
            borders,
            fill,
        })
    }

    fn paragraph(&mut self, element: &Element, parent: usize) -> Result<Paragraph, DocxError> {
        let id = self.id();
        let properties = element.child(&format!("{}pPr", self.w));
        let style = properties
            .and_then(|p| p.child(&format!("{}pStyle", self.w)))
            .map(|s| s.attr(self.xml, &format!("{}val", self.w)))
            .transpose()?
            .flatten();
        let mut layout = match properties {
            Some(properties) => styles::paragraph_format(self.xml, self.w, properties)?,
            None => ParagraphFormat::default(),
        };
        let own = match properties {
            Some(properties) => ListPlace::read(self.xml, self.w, properties)?,
            None => ListPlace::default(),
        };
        let places = &self.sheet.list_places;
        let place = places.get(style.as_deref().unwrap_or(""));
        let place = place.copied().unwrap_or_default().with(own);
        // shortcut: a paragraph that leaves the list of its style keeps the indents of the list, drop them when a document shows it
        if let Some((list, level)) = self.numbering.level(place) {
            if own.is_set() {
                layout = level.layout.clone().with(layout);
            }
            let mark = properties.and_then(|p| p.child(&format!("{}rPr", self.w)));
            let format = match mark {
                Some(mark) => self.sheet.run(self.xml, self.w, mark)?,
                None => CharFormat::default(),
            };
            let item = ListItem {
                list,
                level: place.level.unwrap_or(0),
                format,
            };
            let items = &mut self.sheet.styles.list_items;
            items.insert(element.span.start, item);
        }
        // A table style wins over the document defaults, but not over the paragraph style.
        if let Some(cell) = &self.around {
            if cell.layout != ParagraphFormat::default() {
                let style = self.sheet.own_layouts.get(style.as_deref().unwrap_or(""));
                let style = style.cloned().unwrap_or_default();
                layout = cell.layout.clone().with(style).with(layout);
            }
            if cell.text != CharFormat::default() {
                let text = self.sheet.in_table(style.as_deref(), cell.text.clone());
                let in_tables = &mut self.sheet.styles.in_tables;
                in_tables.insert(element.span.start, text);
            }
        }
        if layout != ParagraphFormat::default() {
            let own = &mut self.sheet.styles.own_layouts;
            own.insert(element.span.start, layout);
        }
        let section = properties.and_then(|p| p.child(&format!("{}sectPr", self.w)));
        if let Some(section) = section {
            let section = self.section(section)?;
            let sections = &mut self.sheet.styles.sections;
            sections.insert(element.span.start, section);
        }
        let mut inlines = Vec::new();
        self.inlines(element, &mut inlines)?;
        Ok(Paragraph {
            id,
            style,
            inlines,
            source: element.span.clone(),
            parent,
            ends_section: section.is_some(),
            format: ParagraphFormat::default(),
        })
    }

    fn inlines(&mut self, parent: &Element, out: &mut Vec<Inline>) -> Result<(), DocxError> {
        let opaque = |source: Range<usize>, kind| Inline::Opaque { source, kind };
        for child in &parent.children {
            if self.local(child) == "fldSimple" {
                let code = child.attr(self.xml, &format!("{}instr", self.w))?;
                if let Some(field) = code.and_then(|code| field(&code)) {
                    let fields = &mut self.sheet.styles.fields;
                    fields.insert(child.span.start, field);
                }
            }
            let content = match self.local(child) {
                "pPr" => continue,
                "r" => {
                    self.run(child, out)?;
                    continue;
                }
                "hyperlink" | "ins" | "moveTo" | "smartTag" | "customXml" | "fldSimple" | "dir"
                | "bdo" => Some(child),
                "sdt" => child.child(&format!("{}sdtContent", self.w)),
                _ => None,
            };
            match content {
                // Keep the tags verbatim and leave the text between them editable.
                Some(inner) if !inner.is_empty_tag() => {
                    out.push(opaque(
                        child.span.start..inner.content.start,
                        OpaqueKind::Open,
                    ));
                    self.inlines(inner, out)?;
                    out.push(opaque(inner.content.end..child.span.end, OpaqueKind::Close));
                }
                _ => {
                    let kind = match split(child.name).1 {
                        "AlternateContent" | "oMath" | "oMathPara" | "subDoc" => OpaqueKind::Object,
                        _ => OpaqueKind::Hidden,
                    };
                    out.push(opaque(child.span.clone(), kind));
                }
            }
        }
        Ok(())
    }

    /// The place of a floating picture, if it is one that can be shown.
    fn float(&self, anchor: &Element) -> Result<Option<Float>, DocxError> {
        let side = |name: &str| -> Result<Option<(Origin, Spot)>, DocxError> {
            let Some(position) = part(anchor, name) else {
                return Ok(None);
            };
            let origin = match position.attr(self.xml, "relativeFrom")?.as_deref() {
                Some("page") => Origin::Page,
                Some("margin") => Origin::Margins,
                Some("column" | "paragraph") => Origin::Paragraph,
                _ => return Ok(None),
            };
            let text = |name| part(position, name).map(|e| e.text(self.xml)).transpose();
            let offset = text("posOffset")?.and_then(|v| v.trim().parse::<i64>().ok());
            let spot = match (offset, text("align")?.as_deref().map(str::trim)) {
                (Some(v), _) => Spot::Offset((v / i64::from(EMU)) as i32),
                (_, Some("left" | "top" | "inside")) => Spot::Start,
                (_, Some("center")) => Spot::Center,
                (_, Some("right" | "bottom" | "outside")) => Spot::End,
                _ => return Ok(None),
            };
            Ok(Some((origin, spot)))
        };
        let (Some(x), Some(y)) = (side("positionH")?, side("positionV")?) else {
            return Ok(None);
        };
        let behind = anchor.attr(self.xml, "behindDoc")?;
        let room = |name| -> Result<u32, DocxError> {
            let value = anchor.attr(self.xml, name)?;
            Ok(value.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0) / EMU)
        };
        let wrap = match (part(anchor, "wrapNone"), y.0) {
            (Some(_), _) if matches!(behind.as_deref(), Some("1" | "true")) => Wrap::Behind,
            (Some(_), _) => Wrap::InFront,
            _ => {
                let (above, below) = (room("distT")?, room("distB")?);
                let is_beside = ["wrapSquare", "wrapTight", "wrapThrough"];
                if let Some(kind) = is_beside.iter().find_map(|name| part(anchor, name)) {
                    // Room wider than any page keeps text off that side.
                    let side = kind.attr(self.xml, "wrapText")?;
                    let (right, left) = match side.as_deref() {
                        Some("left") => (31680, room("distL")?),
                        Some("right") => (room("distR")?, 31680),
                        _ => (room("distR")?, room("distL")?),
                    };
                    let sides = [above, right, below, left];
                    match side.as_deref() {
                        Some("largest") => Wrap::AroundWidest(sides),
                        _ => Wrap::Around(sides),
                    }
                } else if y.0 == Origin::Paragraph {
                    Wrap::Below(above, below)
                } else {
                    // As wide as any page, so that no text goes next to it.
                    Wrap::Around([above, 31680, below, 31680])
                }
            }
        };
        Ok(Some(Float { x, y, wrap }))
    }

    /// The outline that text next to a floating picture follows, empty if it keeps off the whole box.
    fn contour(&self, anchor: &Element) -> Result<Vec<(i32, i32)>, DocxError> {
        let kinds = ["wrapTight", "wrapThrough"];
        let kind = kinds.iter().find_map(|name| part(anchor, name));
        let Some(polygon) = kind.and_then(|kind| part(kind, "wrapPolygon")) else {
            return Ok(Vec::new());
        };
        let mut points = Vec::new();
        for point in &polygon.children {
            let side = |name| -> Result<Option<i32>, DocxError> {
                let value = point.attr(self.xml, name)?;
                // A contour may reach a little past the picture, but not over the whole page.
                Ok(value
                    .and_then(|v| v.parse::<i32>().ok())
                    .map(|v| v.clamp(-21600, 43200)))
            };
            if let (Some(x), Some(y)) = (side("x")?, side("y")?) {
                points.push((x, y));
            }
        }
        // Without any height there is nothing to follow.
        if points.iter().all(|p| p.1 == points[0].1) {
            points.clear();
        }
        Ok(points)
    }

    /// The picture in a `drawing`.
    fn image(&self, drawing: &Element) -> Result<Option<Image>, DocxError> {
        let child = part;
        let (inline, float) = match (child(drawing, "inline"), child(drawing, "anchor")) {
            (Some(inline), _) => (inline, None),
            (None, Some(anchor)) => match self.float(anchor)? {
                Some(float) => (anchor, Some(float)),
                None => return Ok(None),
            },
            (None, None) => return Ok(None),
        };
        let path = ["graphic", "graphicData", "pic", "blipFill"];
        let fill = path.iter().try_fold(inline, |e, name| child(e, name));
        let (Some(extent), Some(fill)) = (child(inline, "extent"), fill) else {
            return Ok(None);
        };
        let id = child(fill, "blip").map(|b| b.attr(self.xml, "r:embed"));
        let id = id.transpose()?.flatten();
        let Some(data) = id.and_then(|id| self.images.get(&id)) else {
            return Ok(None);
        };
        let number = |e: Option<&Element>, name| -> Result<u32, DocxError> {
            let value = e.map(|e| e.attr(self.xml, name)).transpose()?.flatten();
            Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
        };
        let crop = child(fill, "srcRect");
        Ok(Some(Image {
            id: drawing.span.start,
            shape: None,
            width: number(Some(extent), "cx")? / EMU,
            height: number(Some(extent), "cy")? / EMU,
            crop: [
                number(crop, "l")?,
                number(crop, "t")?,
                number(crop, "r")?,
                number(crop, "b")?,
            ],
            room: [0; 4],
            contour: match float {
                Some(_) => self.contour(inline)?,
                None => Vec::new(),
            },
            float,
            data: data.clone(),
        }))
    }

    fn run(&mut self, run: &Element, out: &mut Vec<Inline>) -> Result<(), DocxError> {
        let properties = run.child(&format!("{}rPr", self.w));
        if let Some(properties) = properties {
            let format = self.sheet.run(self.xml, self.w, properties)?;
            if format != CharFormat::default() {
                let runs = &mut self.sheet.styles.runs;
                runs.insert(properties.span.start, format);
            }
        }
        let format = RunFormat {
            source: properties.map(|r| r.span.clone()),
            ..RunFormat::default()
        };
        let mut text = String::new();
        let flush = |text: &mut String, out: &mut Vec<Inline>| {
            if !text.is_empty() {
                out.push(Inline::Text {
                    text: std::mem::take(text),
                    format: format.clone(),
                });
            }
        };
        for child in &run.children {
            match self.local(child) {
                "rPr" | "lastRenderedPageBreak" => {}
                "t" => {
                    let value = child.text(self.xml)?;
                    let keep = child.attr(self.xml, "xml:space")?.as_deref() == Some("preserve");
                    text.push_str(if keep {
                        &value
                    } else {
                        value.trim_matches([' ', '\t', '\r', '\n'])
                    });
                }
                "tab" => text.push('\t'),
                "cr" => text.push('\n'),
                "noBreakHyphen" => text.push('\u{2011}'),
                "br" if matches!(
                    child.attr(self.xml, &format!("{}type", self.w))?.as_deref(),
                    None | Some("textWrapping")
                ) =>
                {
                    text.push('\n')
                }
                local => {
                    flush(&mut text, out);
                    let kind = format!("{}type", self.w);
                    if local == "br" && child.attr(self.xml, &kind)?.as_deref() == Some("page") {
                        let breaks = &mut self.sheet.styles.page_breaks;
                        breaks.insert(child.span.start);
                    }
                    if local == "drawing"
                        && let Some(image) = self.image(child)?
                    {
                        let images = &mut self.sheet.styles.images;
                        images.insert(child.span.start, Arc::new(image));
                    }
                    if local == "instrText"
                        && let Some((_, code)) = self.fields.last_mut()
                    {
                        code.push_str(&child.text(self.xml)?);
                    }
                    let kind = match local {
                        "fldChar" => {
                            let kind = child.attr(self.xml, &format!("{}fldCharType", self.w))?;
                            match kind.as_deref() {
                                Some("begin") => {
                                    self.fields.push((child.span.start, String::new()));
                                    OpaqueKind::Open
                                }
                                Some("end") => {
                                    if let Some((start, code)) = self.fields.pop()
                                        && let Some(field) = field(&code)
                                    {
                                        self.sheet.styles.fields.insert(start, field);
                                    }
                                    OpaqueKind::Close
                                }
                                _ => OpaqueKind::Hidden,
                            }
                        }
                        "instrText" | "delText" | "delInstrText" | "commentReference"
                        | "annotationRef" => OpaqueKind::Hidden,
                        _ => OpaqueKind::Object,
                    };
                    out.push(Inline::Opaque {
                        source: child.span.clone(),
                        kind,
                    });
                }
            }
        }
        flush(&mut text, out);
        Ok(())
    }
}

/// `runs` are the outermost runs of the whole part. A `copy` is a further paragraph from one source.
fn write_paragraph(
    xml: &str,
    runs: &[&Element],
    p: &Paragraph,
    inherited: Option<CharFormat>,
    copy: bool,
    out: &mut String,
) -> Result<(), DocxError> {
    let source = &xml[p.source.clone()];
    // The fragment was well formed when the document was read.
    let element = xml::parse(source)?;
    let w = split(element.name).0;

    let tag = &source[..element.content.start];
    let tag = tag.strip_suffix("/>").unwrap_or(&tag[..tag.len() - 1]);
    if copy {
        out.push_str(&without_ids(tag));
    } else {
        out.push_str(tag);
    }
    out.push('>');
    let mut kept = String::new();
    if let Some(properties) = element.child(&format!("{w}pPr")) {
        match properties.child(&format!("{w}sectPr")) {
            // The section break moved on to the second half of a split.
            Some(section) if !p.ends_section => {
                kept.push_str(&source[properties.span.start..section.span.start]);
                kept.push_str(&source[section.span.end..properties.span.end]);
            }
            _ => kept.push_str(&source[properties.span.clone()]),
        }
    }
    out.push_str(&styles::paragraph_properties(w, &kept, p.format.clone())?);

    for inline in &p.inlines {
        match inline {
            Inline::Text { text, .. } if text.is_empty() => {}
            Inline::Text { text, format } => {
                let source = format.source.clone().map_or("", |f| &xml[f]);
                let properties =
                    styles::run_properties(w, source, &format.changes, inherited.as_ref())?;
                write_run(w, &properties, text, out)?;
            }
            Inline::Opaque { source: span, .. } => {
                // Content taken from inside a run needs a run around it again.
                let after = runs.partition_point(|r| r.content.start <= span.start);
                let run = runs[..after].last().filter(|r| span.end <= r.content.end);
                match run {
                    Some(run) => {
                        let format = run
                            .child(&format!("{w}rPr"))
                            .map_or("", |f| &xml[f.span.clone()]);
                        out.push_str(&format!("<{w}r>{format}{}</{w}r>", &xml[span.clone()]));
                    }
                    None => out.push_str(&xml[span.clone()]),
                }
            }
        }
    }
    out.push_str(&format!("</{w}p>"));
    Ok(())
}

/// Drops the attributes that must be unique in the file (`w14:paraId`, `w14:textId`).
fn without_ids(tag: &str) -> String {
    let mut tag = tag.to_owned();
    for name in [":paraId=", ":textId="] {
        let Some(at) = tag.find(name) else { continue };
        let value = at + name.len();
        let start = tag[..at].rfind(char::is_whitespace);
        let end = tag[value..]
            .chars()
            .next()
            .and_then(|quote| tag[value + 1..].find(quote));
        if let (Some(start), Some(end)) = (start, end) {
            tag.replace_range(start..value + 1 + end + 1, "");
        }
    }
    tag
}

/// Outermost runs below `parent`, in source order.
fn collect_runs<'e, 'x>(parent: &'e Element<'x>, name: &str, out: &mut Vec<&'e Element<'x>>) {
    for child in &parent.children {
        if child.name == name {
            out.push(child);
        } else {
            collect_runs(child, name, out);
        }
    }
}

fn write_run(w: &str, format: &str, text: &str, out: &mut String) -> Result<(), DocxError> {
    out.push_str(&format!("<{w}r>{format}"));
    for piece in text.split_inclusive(['\t', '\n', '\u{2011}']) {
        let mut chars = piece.chars();
        let special = match chars.next_back() {
            Some('\t') => "tab",
            Some('\n') => "br",
            Some('\u{2011}') => "noBreakHyphen",
            _ => "",
        };
        let plain = if special.is_empty() {
            piece
        } else {
            chars.as_str()
        };
        if let Some(c) = plain
            .chars()
            .find(|c| matches!(c, '\0'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}'))
        {
            return Err(DocxError::InvalidCharacter(c as u32));
        }
        if !plain.is_empty() {
            out.push_str(&format!(
                "<{w}t xml:space=\"preserve\">{}</{w}t>",
                partial_escape(plain)
            ));
        }
        if !special.is_empty() {
            out.push_str(&format!("<{w}{special}/>"));
        }
    }
    out.push_str(&format!("</{w}r>"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{EditError, OBJECT, Op};
    use std::io::{Cursor, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    const RELS: &str = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;

    fn docx(body: &str) -> Vec<u8> {
        let document = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
        );
        zipped(&[("_rels/.rels", RELS), ("word/document.xml", &document)])
    }

    fn sheet(styles: &str) -> StyleSheet {
        StyleSheet::read(styles, Theme::default(), &Numbering::default()).unwrap()
    }

    fn zipped(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in parts.iter().copied() {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn texts(document: &Document) -> Vec<String> {
        document.paragraphs().iter().map(|p| p.text()).collect()
    }

    /// Edits the nth paragraph, saves, and returns the new document XML after checking it reopens.
    fn edit(body: &str, nth: usize, range: Range<usize>, text: &str) -> String {
        let file = Docx::open(docx(body)).unwrap();
        let mut document = file.document().clone();
        let node = document.paragraphs()[nth].id;
        document
            .apply(Op::ReplaceText {
                node,
                range,
                text: text.into(),
            })
            .unwrap();
        let reopened = Docx::open(file.save(&document).unwrap()).unwrap();
        assert_eq!(texts(reopened.document()), texts(&document));
        reopened.xml
    }

    #[test]
    fn reads_text_and_nested_tables() {
        let file = Docx::open(docx(
            r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>A &amp; &#48;</w:t><w:tab/><w:t xml:space="preserve"> b</w:t></w:r></w:p>
            <w:tbl><w:tr><w:tc><w:p><w:r><w:t>셀</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p/></w:tc></w:tr></w:tbl></w:tc></w:tr></w:tbl>
            <w:sdt><w:sdtContent><w:p><w:r><w:t>control</w:t></w:r></w:p></w:sdtContent></w:sdt>"#,
        ))
        .unwrap();
        assert_eq!(texts(file.document()), ["A & 0\t b", "셀", "", "control"]);
        assert_eq!(
            file.document().paragraphs()[0].style.as_deref(),
            Some("Heading1")
        );
    }

    #[test]
    fn resolves_paragraph_layout() {
        let styles = r#"<w:styles>
            <w:docDefaults><w:pPrDefault><w:pPr><w:spacing w:after="160"/></w:pPr></w:pPrDefault></w:docDefaults>
            <w:style w:type="paragraph" w:styleId="Title"><w:pPr><w:jc w:val="center"/><w:spacing w:before="240" w:line="360"/><w:ind w:firstLine="200"/></w:pPr></w:style>
            <w:style w:type="paragraph" w:styleId="Sub"><w:basedOn w:val="Title"/><w:pPr><w:ind w:start="720" w:right="-5"/></w:pPr></w:style>
        </w:styles>"#;
        let document = r#"<w:document><w:body><w:p/>
            <w:p><w:pPr><w:pStyle w:val="Sub"/></w:pPr></w:p>
            <w:p><w:pPr><w:pStyle w:val="Sub"/><w:spacing w:after="0" w:line="300" w:lineRule="exact"/><w:ind w:left="x" w:hanging="100"/><w:jc w:val="both"/></w:pPr></w:p>
        </w:body></w:document>"#;
        let file = Docx::open(zipped(&[
            ("_rels/.rels", RELS),
            ("word/document.xml", document),
            (
                "word/_rels/document.xml.rels",
                r#"<Relationships><Relationship Type="x/styles" Target="styles.xml"/></Relationships>"#,
            ),
            ("word/styles.xml", styles),
        ]))
        .unwrap();
        let d = file.document();
        let layouts: Vec<_> = d.paragraphs().iter().map(|p| d.styles.layout(p)).collect();
        let plain = ParagraphFormat {
            space_after: Some(160),
            ..ParagraphFormat::default()
        };
        let sub = ParagraphFormat {
            align: Some(model::Align::Center),
            space_before: Some(240),
            indent_left: Some(720),
            indent_right: Some(0),
            first_line: Some(200),
            line_spacing: Some(model::LineSpacing::Multiple(360)),
            ..plain.clone()
        };
        let own = ParagraphFormat {
            align: Some(model::Align::Justify),
            space_after: Some(0),
            first_line: Some(-100),
            line_spacing: Some(model::LineSpacing::Exactly(300)),
            ..sub.clone()
        };
        assert_eq!(layouts, [plain, sub, own]);
    }

    #[test]
    fn reads_tab_stops() {
        let styles = r#"<w:styles><w:style w:type="paragraph" w:styleId="Toc"><w:pPr><w:tabs>
            <w:tab w:val="right" w:leader="dot" w:pos="9000"/><w:tab w:val="left" w:pos="400"/>
        </w:tabs></w:pPr></w:style></w:styles>"#;
        let document = r#"<w:document><w:body><w:p><w:pPr><w:pStyle w:val="Toc"/><w:tabs>
            <w:tab w:val="clear" w:pos="400"/><w:tab w:val="decimal" w:pos="800"/><w:tab w:val="left" w:pos="x"/>
        </w:tabs></w:pPr></w:p></w:body></w:document>"#;
        let file = Docx::open(zipped(&[
            ("_rels/.rels", RELS),
            ("word/document.xml", document),
            (
                "word/_rels/document.xml.rels",
                r#"<Relationships><Relationship Type="x/styles" Target="styles.xml"/><Relationship Type="x/settings" Target="settings.xml"/></Relationships>"#,
            ),
            ("word/styles.xml", styles),
            (
                "word/settings.xml",
                r#"<w:settings><w:defaultTabStop w:val="800"/><w:compat><w:doNotUseHTMLParagraphAutoSpacing/></w:compat></w:settings>"#,
            ),
        ]))
        .unwrap();
        let d = file.document();
        assert_eq!(d.styles.default_tab, Some(800));
        assert!(d.styles.adds_spaces);
        let tabs = d.styles.layout(d.paragraphs()[0]).tabs;
        let tabs: Vec<_> = tabs.iter().map(|t| (t.at, t.align, t.leader)).collect();
        use model::TabAlign::{Clear, Decimal, Right};
        assert_eq!(
            tabs,
            [
                (400, Clear, None),
                (800, Decimal, None),
                (9000, Right, Some('.'))
            ]
        );
    }

    #[test]
    fn alignment_changes_nothing_else() {
        let cases = [
            ("", r#"<w:pPr><w:jc w:val="center"/></w:pPr>"#),
            ("<w:pPr/>", r#"<w:pPr><w:jc w:val="center"/></w:pPr>"#),
            (
                r#"<w:pPr><w:ind w:left="9"/><w:jc w:val="both"/><w:rPr><w:b/></w:rPr></w:pPr>"#,
                r#"<w:pPr><w:ind w:left="9"/><w:jc w:val="center"/><w:rPr><w:b/></w:rPr></w:pPr>"#,
            ),
            (
                r#"<w:pPr><w:keepNext/><w:outlineLvl w:val="1"/><w:sectPr/></w:pPr>"#,
                r#"<w:pPr><w:keepNext/><w:jc w:val="center"/><w:outlineLvl w:val="1"/><w:sectPr/></w:pPr>"#,
            ),
            (
                r#"<w:pPr><w:keepNext/></w:pPr>"#,
                r#"<w:pPr><w:keepNext/><w:jc w:val="center"/></w:pPr>"#,
            ),
        ];
        for (before, after) in cases {
            let file = Docx::open(docx(&format!("<w:p>{before}</w:p><w:p/>"))).unwrap();
            let mut d = file.document().clone();
            let node = d.paragraphs()[0].id;
            let align = Some(model::Align::Center);
            let format = ParagraphFormat {
                align,
                ..ParagraphFormat::default()
            };
            let undo = d.apply(Op::FormatParagraph { node, format }).unwrap();
            let saved = Docx::open(file.save(&d).unwrap()).unwrap();
            let expected = format!("<w:p>{after}</w:p><w:p/>");
            assert!(saved.xml.contains(&expected), "{}", saved.xml);
            let reopened = saved.document();
            let layout = |d: &Document| d.styles.layout(d.paragraphs()[0]).align;
            assert_eq!((layout(&d), layout(reopened)), (align, align));
            d.apply(undo).unwrap();
            assert_eq!(&d, file.document());
        }
    }

    #[test]
    fn spacing_and_indents_keep_what_was_not_changed() {
        let before = r#"<w:pPr><w:spacing w:beforeLines="50" w:before='120' w:afterAutospacing="1"/><w:jc w:val="both"/></w:pPr>"#;
        let after = r#"<w:pPr><w:spacing w:beforeLines="50" w:before='120' w:after="0" w:line="360" w:lineRule="auto"/><w:ind w:left="720" w:hanging="360"/><w:jc w:val="both"/></w:pPr>"#;
        let file = Docx::open(docx(&format!("<w:p>{before}</w:p>"))).unwrap();
        let mut d = file.document().clone();
        let node = d.paragraphs()[0].id;
        let format = ParagraphFormat {
            space_after: Some(0),
            indent_left: Some(720),
            first_line: Some(-360),
            line_spacing: Some(model::LineSpacing::Multiple(360)),
            ..ParagraphFormat::default()
        };
        d.apply(Op::FormatParagraph { node, format }).unwrap();
        let saved = Docx::open(file.save(&d).unwrap()).unwrap();
        assert!(saved.xml.contains(after), "{}", saved.xml);
        let layout = |d: &Document| d.styles.layout(d.paragraphs()[0]);
        assert_eq!(layout(&d), layout(saved.document()));
    }

    #[test]
    fn resolves_character_formatting() {
        let styles = r#"<x:styles>
            <x:docDefaults><x:rPrDefault><x:rPr><x:sz x:val="22"/></x:rPr></x:rPrDefault></x:docDefaults>
            <x:style x:type="paragraph" x:default="1" x:styleId="Normal"><x:rPr><x:color x:val="auto"/></x:rPr></x:style>
            <x:style x:type="paragraph" x:styleId="Head"><x:basedOn x:val="Normal"/><x:rPr><x:b/><x:sz x:val="40"/></x:rPr></x:style>
            <x:style x:type="paragraph" x:styleId="Loop"><x:basedOn x:val="Loop"/><x:rPr><x:i/></x:rPr></x:style>
            <x:style x:type="character" x:styleId="Red"><x:rPr><x:color x:val="FF0000"/><x:u x:val="single"/></x:rPr></x:style>
        </x:styles>"#;
        let document = r#"<w:document><w:body>
            <w:p><w:pPr><w:pStyle w:val="Head"/></w:pPr><w:r><w:t>a</w:t></w:r><w:r><w:rPr><w:rStyle w:val="Red"/><w:b w:val="0"/><w:u w:val="none"/></w:rPr><w:t>b</w:t></w:r></w:p>
            <w:p><w:r><w:t>c</w:t></w:r></w:p><w:p><w:pPr><w:pStyle w:val="Loop"/></w:pPr><w:r><w:t>d</w:t></w:r></w:p>
        </w:body></w:document>"#;
        let file = Docx::open(zipped(&[
            ("_rels/.rels", RELS),
            ("word/document.xml", document),
            (
                "word/_rels/document.xml.rels",
                r#"<Relationships><Relationship Type="x/styles" Target="styles.xml"/></Relationships>"#,
            ),
            ("word/styles.xml", styles),
        ]))
        .unwrap();
        let document = file.document();
        let formats: Vec<CharFormat> = document
            .paragraphs()
            .iter()
            .flat_map(|p| p.inlines.iter().map(move |i| (*p, i)))
            .filter_map(|(p, inline)| match inline {
                Inline::Text { format, .. } => Some(document.styles.resolve(p, format)),
                Inline::Opaque { .. } => None,
            })
            .collect();
        let normal = CharFormat {
            color: Some(0),
            half_points: Some(22),
            ..CharFormat::default()
        };
        let head = CharFormat {
            bold: Some(true),
            half_points: Some(40),
            ..normal.clone()
        };
        let red = CharFormat {
            bold: Some(false),
            underline: Some(false),
            color: Some(0xff0000),
            ..head.clone()
        };
        let looped = CharFormat {
            italic: Some(true),
            half_points: Some(22),
            ..CharFormat::default()
        };
        assert_eq!(formats, [head, red, normal, looped]);
    }

    #[test]
    fn resolves_theme_fonts() {
        let styles = r#"<w:styles><w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:asciiTheme="minorHAnsi" w:eastAsiaTheme="minorEastAsia"/></w:rPr></w:rPrDefault></w:docDefaults></w:styles>"#;
        let theme = r#"<a:theme><a:themeElements><a:fontScheme><a:majorFont><a:latin typeface="Major"/><a:ea typeface="바탕"/></a:majorFont><a:minorFont><a:latin typeface="Minor"/><a:ea typeface=""/><a:font script="Jpan" typeface="J"/><a:font script="Hang" typeface="맑은 고딕"/></a:minorFont></a:fontScheme></a:themeElements></a:theme>"#;
        let document = r#"<w:document><w:body><w:p><w:r><w:t>a</w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="X" w:asciiTheme="majorAscii" w:eastAsiaTheme="majorEastAsia"/></w:rPr><w:t>b</w:t></w:r><w:r><w:rPr><w:rFonts w:hAnsi="Arial"/></w:rPr><w:t>c</w:t></w:r></w:p></w:body></w:document>"#;
        let fonts = |theme: &str| -> Vec<(Option<String>, Option<String>)> {
            let file = Docx::open(zipped(&[
                ("_rels/.rels", RELS),
                ("word/document.xml", document),
                (
                    "word/_rels/document.xml.rels",
                    r#"<Relationships><Relationship Type="x/styles" Target="styles.xml"/><Relationship Type="x/theme" Target="theme/theme1.xml"/></Relationships>"#,
                ),
                ("word/styles.xml", styles),
                ("word/theme/theme1.xml", theme),
            ]))
            .unwrap();
            let d = file.document();
            let inlines = d.paragraphs()[0].inlines.iter();
            inlines
                .filter_map(|inline| match inline {
                    Inline::Text { format, .. } => {
                        Some(d.styles.resolve(d.paragraphs()[0], format))
                    }
                    Inline::Opaque { .. } => None,
                })
                .map(|f| {
                    let name = |font: Option<Arc<str>>| font.map(|f| f.to_string());
                    (name(f.latin_font), name(f.east_asian_font))
                })
                .collect()
        };
        let pair =
            |latin: &str, east_asian: &str| Some((Some(latin.into()), Some(east_asian.into())));
        let expected = [
            pair("Minor", "맑은 고딕"),
            pair("Major", "바탕"),
            pair("Arial", "맑은 고딕"),
        ];
        assert_eq!(fonts(theme), expected.map(Option::unwrap));
        // Without a readable theme only the names that are given count.
        let named = |latin: &str| (Some(latin.to_owned()), None);
        assert_eq!(fonts("<broken"), [(None, None), named("X"), named("Arial")]);
    }

    #[test]
    fn opens_with_broken_or_missing_styles() {
        let rels =
            r#"<Relationships><Relationship Type="x/styles" Target="styles.xml"/></Relationships>"#;
        let document =
            "<w:document><w:body><w:p><w:r><w:t>a</w:t></w:r></w:p></w:body></w:document>";
        let parts = [
            ("_rels/.rels", RELS),
            ("word/document.xml", document),
            ("word/_rels/document.xml.rels", rels),
            ("word/styles.xml", "<w:styles><w:style>"),
        ];
        for parts in [&parts[..], &parts[..3]] {
            let file = Docx::open(zipped(parts)).unwrap();
            assert_eq!(texts(file.document()), ["a"]);
        }
    }

    #[test]
    fn unchanged_save_is_byte_identical() {
        let bytes = docx("<w:p><w:r><w:t>x</w:t></w:r></w:p>");
        let file = Docx::open(bytes.clone()).unwrap();
        assert_eq!(file.save(file.document()).unwrap(), bytes);
    }

    #[test]
    fn edit_rewrites_only_its_paragraph() {
        let first = r#"<w:p w:rsidR="1" ><w:r ><w:t>one</w:t></w:r></w:p>"#;
        let last = "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>three</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:sectPr/>";
        let xml = edit(
            &format!(
                r#"{first}<w:p w:rsidR="2"><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>two</w:t></w:r></w:p>{last}"#
            ),
            1,
            0..3,
            "<둘>\t2",
        );
        assert!(xml.contains(&format!(
            r#"{first}<w:p w:rsidR="2"><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">&lt;둘&gt;</w:t><w:tab/><w:t xml:space="preserve">2</w:t></w:r></w:p>{last}"#
        )));
    }

    #[test]
    fn reads_images_in_the_text() {
        let drawing = |place: &str, id: &str| {
            format!(
                r#"<w:r><w:drawing><wp:{place}><wp:extent cx="914400" cy="457200"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="{id}"/><a:srcRect l="25000" b="-5"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:{place}></w:drawing></w:r>"#
            )
        };
        let runs = [
            drawing("inline", "i"),
            drawing("anchor", "i"),
            drawing("inline", "missing"),
        ];
        let document = format!(
            r#"<w:document xmlns:w="w"><w:body><w:p>{}</w:p></w:body></w:document>"#,
            runs.concat()
        );
        let file = Docx::open(zipped(&[
            ("_rels/.rels", RELS),
            ("word/document.xml", &document),
            (
                "word/_rels/document.xml.rels",
                r#"<Relationships><Relationship Id="i" Type="x/image" Target="media/a.png"/><Relationship Id="missing" Type="x/image" Target="media/b.png"/></Relationships>"#,
            ),
            ("word/media/a.png", "data"),
        ]))
        .unwrap();
        let images: Vec<_> = file.document().styles.images.values().collect();
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].width, images[0].height), (1440, 720));
        assert_eq!(images[0].crop, [25000, 0, 0, 0]);
        assert_eq!(&*images[0].data, b"data");
    }

    #[test]
    fn reads_floating_images() {
        let anchor = |behind: u8, from: &str, wrap: &str| {
            format!(
                r#"<w:r><w:drawing><wp:anchor behindDoc="{behind}" distT="6350" distB="12700" distL="19050" distR="25400"><wp:positionH relativeFrom="margin"><wp:align>right</wp:align></wp:positionH><wp:positionV relativeFrom="{from}"><wp:posOffset>-12700</wp:posOffset></wp:positionV><wp:extent cx="914400" cy="457200"/><wp:{wrap}/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="i"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r>"#
            )
        };
        let runs = [
            anchor(1, "page", "wrapNone"),
            anchor(0, "paragraph", "wrapNone"),
            anchor(0, "paragraph", "wrapSquare"),
            anchor(0, "paragraph", r#"wrapSquare wrapText="left""#),
            anchor(0, "paragraph", r#"wrapTight wrapText="right""#).replace(
                r#""right"/>"#,
                r#""right"><wp:wrapPolygon><wp:start x="0" y="-50"/><wp:lineTo x="21600" y="21600"/><wp:lineTo x="0" y="99999"/></wp:wrapPolygon></wp:wrapTight>"#,
            ),
            anchor(0, "paragraph", r#"wrapSquare wrapText="largest""#),
            anchor(0, "paragraph", "wrapTopAndBottom"),
            anchor(0, "page", "wrapTopAndBottom"),
            // Not shown yet.
            anchor(0, "line", "wrapNone"),
        ];
        let document = format!(
            r#"<w:document xmlns:w="w"><w:body><w:p>{}</w:p></w:body></w:document>"#,
            runs.concat()
        );
        let file = Docx::open(zipped(&[
            ("_rels/.rels", RELS),
            ("word/document.xml", &document),
            (
                "word/_rels/document.xml.rels",
                r#"<Relationships><Relationship Id="i" Type="x/image" Target="media/a.png"/></Relationships>"#,
            ),
            ("word/media/a.png", "data"),
        ]))
        .unwrap();
        let contours = file.document().styles.images.values();
        let contours: Vec<_> = contours.map(|image| image.contour.clone()).collect();
        assert_eq!(contours[4], [(0, -50), (21600, 21600), (0, 43200)]);
        assert!(contours[3].is_empty());
        let images = file.document().styles.images.values();
        let found: Vec<_> = images.map(|image| image.float.unwrap()).collect();
        let float = |origin, wrap| Float {
            x: (Origin::Margins, Spot::End),
            y: (origin, Spot::Offset(-20)),
            wrap,
        };
        assert_eq!(
            found,
            [
                float(Origin::Page, Wrap::Behind),
                float(Origin::Paragraph, Wrap::InFront),
                float(Origin::Paragraph, Wrap::Around([10, 40, 20, 30])),
                float(Origin::Paragraph, Wrap::Around([10, 31680, 20, 30])),
                float(Origin::Paragraph, Wrap::Around([10, 40, 20, 31680])),
                float(Origin::Paragraph, Wrap::AroundWidest([10, 40, 20, 30])),
                float(Origin::Paragraph, Wrap::Below(10, 20)),
                float(Origin::Page, Wrap::Around([10, 31680, 20, 31680])),
            ]
        );
    }

    #[test]
    fn edit_keeps_objects_links_and_fields() {
        let body = r#"<w:p><w:r><w:rPr><w:i/></w:rPr><w:t>a</w:t><w:drawing><x/></w:drawing></w:r><w:hyperlink w:anchor="h"><w:r><w:t>link</w:t></w:r></w:hyperlink><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:bookmarkEnd w:id="0"/></w:p>"#;
        let file = Docx::open(docx(body)).unwrap();
        assert_eq!(texts(file.document()), [format!("a{OBJECT}link")]);
        let xml = edit(body, 0, 2..6, "text");
        for kept in [
            r#"<w:r><w:rPr><w:i/></w:rPr><w:drawing><x/></w:drawing></w:r>"#,
            r#"<w:hyperlink w:anchor="h"><w:r><w:t xml:space="preserve">text</w:t></w:r></w:hyperlink>"#,
            r#"<w:r><w:fldChar w:fldCharType="begin"/></w:r><w:bookmarkEnd w:id="0"/></w:p>"#,
        ] {
            assert!(xml.contains(kept), "{kept} missing in {xml}");
        }
        let xml = edit(body, 0, 1..2, "");
        assert!(
            !xml.contains("drawing") && xml.contains("bookmarkEnd"),
            "{xml}"
        );
    }

    #[test]
    fn format_changes_keep_other_properties() {
        let file = Docx::open(docx(
            r#"<w:p><w:r><w:rPr><w:rFonts w:asciiTheme="minorHAnsi" w:ascii="A" w:cs="D"/><w:b w:val="0"/><w:dstrike/><w:sz w:val="20"/><w:u w:val="double"/><w:lang/></w:rPr><w:t>ab</w:t></w:r><w:r><w:t>c</w:t></w:r></w:p>"#,
        ))
        .unwrap();
        let mut document = file.document().clone();
        let changes = CharFormat {
            bold: Some(true),
            italic: Some(true),
            underline: Some(false),
            strike: Some(false),
            color: Some(0xff),
            half_points: Some(30),
            latin_font: Some("B & \"C\"".into()),
            east_asian_font: Some("맑은 고딕".into()),
            ..CharFormat::default()
        };
        let node = document.paragraphs()[0].id;
        document
            .apply(Op::Format {
                node,
                range: 1..3,
                changes: changes.clone(),
            })
            .unwrap();
        let saved = Docx::open(file.save(&document).unwrap()).unwrap();
        for expected in [
            r#"<w:r><w:rPr><w:rFonts w:asciiTheme="minorHAnsi" w:ascii="A" w:cs="D"/><w:b w:val="0"/><w:dstrike/><w:sz w:val="20"/><w:u w:val="double"/><w:lang/></w:rPr><w:t xml:space="preserve">a</w:t></w:r>"#,
            r#"<w:r><w:rPr><w:rFonts w:cs="D" w:ascii="B &amp; &quot;C&quot;" w:hAnsi="B &amp; &quot;C&quot;" w:eastAsia="맑은 고딕"/><w:b w:val="1"/><w:i w:val="1"/><w:color w:val="0000FF"/><w:sz w:val="30"/><w:lang/></w:rPr><w:t xml:space="preserve">b</w:t></w:r>"#,
            r#"<w:r><w:rPr><w:rFonts w:ascii="B &amp; &quot;C&quot;" w:hAnsi="B &amp; &quot;C&quot;" w:eastAsia="맑은 고딕"/><w:b w:val="1"/><w:i w:val="1"/><w:color w:val="0000FF"/><w:sz w:val="30"/></w:rPr><w:t xml:space="preserve">c</w:t></w:r>"#,
        ] {
            assert!(saved.xml.contains(expected), "{}", saved.xml);
        }
        // What was shown before saving is shown after reopening.
        let last = |d: &Document| match d.paragraphs()[0].inlines.last() {
            Some(Inline::Text { format, .. }) => d.styles.resolve(d.paragraphs()[0], format),
            _ => panic!("no text"),
        };
        assert_eq!(last(&document), changes);
        let off_left_out = CharFormat {
            underline: None,
            strike: None,
            ..changes
        };
        assert_eq!(last(saved.document()), off_left_out);
    }

    #[test]
    fn off_is_explicit_only_where_something_may_turn_it_on() {
        let run = r#"<w:r><w:rPr><w:b/></w:rPr><w:t>a</w:t></w:r>"#;
        let styled = r#"<w:r><w:rPr><w:rStyle w:val="S"/><w:b/></w:rPr><w:t>a</w:t></w:r>"#;
        let head = |id: &str| format!(r#"<w:pPr><w:pStyle w:val="{id}"/></w:pPr>"#);
        let body = format!(
            "<w:p>{run}</w:p><w:p>{}{run}</w:p><w:p>{}{run}</w:p><w:p>{styled}</w:p><w:tbl><w:tr><w:tc><w:p>{run}</w:p></w:tc></w:tr></w:tbl>",
            head("Head"),
            head("Missing"),
        );
        let document = format!("<w:document><w:body>{body}</w:body></w:document>");
        let rels =
            r#"<Relationships><Relationship Type="x/styles" Target="styles.xml"/></Relationships>"#;
        let good = r#"<w:styles><w:style w:type="paragraph" w:styleId="Head"><w:rPr><w:b/></w:rPr></w:style></w:styles>"#;
        let explicit = |styles: &str| -> Vec<bool> {
            let file = Docx::open(zipped(&[
                ("_rels/.rels", RELS),
                ("word/document.xml", &document),
                ("word/_rels/document.xml.rels", rels),
                ("word/styles.xml", styles),
            ]))
            .unwrap();
            let mut d = file.document().clone();
            let nodes: Vec<NodeId> = d.paragraphs().iter().map(|p| p.id).collect();
            for node in nodes {
                let changes = CharFormat {
                    bold: Some(false),
                    ..CharFormat::default()
                };
                d.apply(Op::Format {
                    node,
                    range: 0..1,
                    changes,
                })
                .unwrap();
            }
            let xml = Docx::open(file.save(&d).unwrap()).unwrap().xml;
            assert!(!xml.contains("<w:b/>"), "{xml}");
            let paragraphs = xml.split("</w:p>").take(5);
            paragraphs
                .map(|p| p.contains(r#"<w:b w:val="0"/>"#))
                .collect()
        };
        assert_eq!(explicit(good), [false, true, true, true, false]);
        assert_eq!(explicit("<broken"), [true; 5]);
    }

    #[test]
    fn split_keeps_section_break_and_unique_ids() {
        let file = Docx::open(docx(
            r#"<w:p w14:paraId="A1" w:rsidR="1"><w:pPr><w:jc/><w:sectPr/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t>ab</w:t></w:r></w:p><w:p/>"#,
        ))
        .unwrap();
        let mut document = file.document().clone();
        let (node, next) = (document.paragraphs()[0].id, document.paragraphs()[1].id);
        let new_node = NodeId(99);
        let undo = document
            .apply(Op::SplitParagraph {
                node,
                at: 1,
                new_node,
            })
            .unwrap();
        assert_eq!(
            document.apply(Op::MergeParagraphs {
                node: new_node,
                next
            }),
            Err(EditError::Separated)
        );
        let saved = Docx::open(file.save(&document).unwrap()).unwrap();
        assert!(saved.xml.contains(concat!(
            r#"<w:p w14:paraId="A1" w:rsidR="1"><w:pPr><w:jc/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">a</w:t></w:r></w:p>"#,
            r#"<w:p w:rsidR="1"><w:pPr><w:jc/><w:sectPr/></w:pPr><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">b</w:t></w:r></w:p><w:p/>"#,
        )), "{}", saved.xml);
        document.apply(undo).unwrap();
        assert_eq!(
            file.save(&document).unwrap(),
            file.save(file.document()).unwrap()
        );
    }

    #[test]
    fn merge_removes_one_paragraph_and_keeps_objects() {
        let file = Docx::open(docx(
            r#"<w:p><w:r><w:t>a</w:t></w:r></w:p><w:p><w:r><w:rPr><w:b/></w:rPr><w:t>b</w:t><w:drawing/></w:r></w:p><w:sdt><w:sdtContent><w:p/></w:sdtContent></w:sdt>"#,
        ))
        .unwrap();
        let mut document = file.document().clone();
        let ids: Vec<NodeId> = document.paragraphs().iter().map(|p| p.id).collect();
        let merge = |node, next| Op::MergeParagraphs { node, next };
        // Merging would leave the content control empty.
        assert_eq!(
            document.apply(merge(ids[1], ids[2])),
            Err(EditError::Separated)
        );
        document.apply(merge(ids[0], ids[1])).unwrap();
        let saved = Docx::open(file.save(&document).unwrap()).unwrap();
        assert!(saved.xml.contains(
            r#"<w:body><w:p><w:r><w:t xml:space="preserve">a</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">b</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:drawing/></w:r></w:p><w:sdt>"#
        ), "{}", saved.xml);
    }

    #[test]
    fn reads_page_setup_and_column_widths() {
        let file = Docx::open(docx(
            r#"<w:p><w:pPr><w:sectPr><w:pgSz w:w="16838" w:h="11906"/><w:pgMar w:top="-720" w:left="x"/></w:sectPr></w:pPr><w:r><w:br w:type="page"/><w:br w:type="column"/></w:r></w:p>
            <w:tbl><w:tblGrid><w:gridCol w:w="3000"/><w:gridCol/></w:tblGrid><w:tr><w:trPr><w:cantSplit w:val="0"/><w:tblHeader/></w:trPr><w:tc><w:tcPr><w:gridSpan w:val="2"/><w:vMerge w:val="restart"/></w:tcPr><w:p/></w:tc></w:tr><w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc></w:tr></w:tbl>
            <w:sectPr><w:type w:val="continuous"/><w:pgSz w:w="99999"/></w:sectPr>"#,
        ))
        .unwrap();
        let d = file.document();
        let first = model::Section {
            width: 16838,
            height: 11906,
            top: 720,
            overlaps: [true, false],
            ..model::Section::default()
        };
        let start = d.paragraphs()[0].source.start;
        assert_eq!(d.styles.sections, BTreeMap::from([(start, first)]));
        let breaks = d.styles.page_breaks.iter();
        let breaks: Vec<_> = breaks.map(|at| &file.xml[*at..][..22]).collect();
        assert_eq!(breaks, [r#"<w:br w:type="page"/><"#]);
        let last = model::Section {
            width: 31680,
            continuous: true,
            ..model::Section::default()
        };
        assert_eq!(d.styles.last_section, last);
        let Block::Table(table) = &*d.blocks[1] else {
            panic!("no table");
        };
        assert_eq!(table.columns, [3000, 0]);
        let rows = table.rows.iter().map(|r| (r.is_header, r.keep_whole));
        assert!(rows.eq([(true, false), (false, false)]));
        let cells = table.cells().map(|c| (c.span, c.continues));
        assert!(cells.eq([(2, false), (1, true)]));
    }

    #[test]
    fn sections_go_on_with_the_headers_before() {
        const OFFICE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let relation = |id: &str, kind: &str| {
            format!(r#"<Relationship Id="{id}" Type="{OFFICE}/{kind}" Target="{id}.xml"/>"#)
        };
        let relations = format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{}{}{}{}</Relationships>"#,
            relation("a", "header"),
            relation("broken", "header"),
            relation("b", "footer"),
            relation("s", "settings"),
        );
        let document = r#"<w:document xmlns:w="w" xmlns:r="r"><w:body>
            <w:p><w:pPr><w:sectPr><w:headerReference w:type="default" r:id="a"/><w:headerReference w:type="first" r:id="broken"/><w:titlePg/></w:sectPr></w:pPr></w:p><w:p/>
            <w:sectPr><w:footerReference w:type="even" r:id="b"/><w:pgMar w:header="300"/><w:pgNumType w:start="5" w:fmt="lowerRoman"/></w:sectPr></w:body></w:document>"#;
        let header = r#"<w:hdr xmlns:w="w"><w:p><w:fldSimple w:instr=" PAGE \* MERGEFORMAT "/></w:p></w:hdr>"#;
        let footer = r#"<w:ftr xmlns:w="w"><w:p><w:r><w:fldChar w:fldCharType="begin"/><w:instrText> NUM</w:instrText><w:instrText>PAGES </w:instrText><w:fldChar w:fldCharType="separate"/><w:t>7</w:t><w:fldChar w:fldCharType="end"/></w:r></w:p></w:ftr>"#;
        let file = Docx::open(zipped(&[
            ("_rels/.rels", RELS),
            ("word/document.xml", document),
            ("word/_rels/document.xml.rels", &relations),
            ("word/a.xml", header),
            ("word/broken.xml", "<w:hdr"),
            ("word/b.xml", footer),
            (
                "word/s.xml",
                r#"<w:settings xmlns:w="w"><w:evenAndOddHeaders/></w:settings>"#,
            ),
        ]))
        .unwrap();
        let styles = &file.document().styles;
        let odd = |odd| Running {
            odd,
            ..Running::default()
        };
        let first = styles.sections.values().next().unwrap();
        assert_eq!((first.headers, first.footers), (odd(Some(0)), odd(None)));
        assert!(first.has_first);
        let last = styles.last_section;
        assert_eq!(last.headers, odd(Some(0)));
        assert_eq!((last.footers.even, last.footers.odd), (Some(1), None));
        assert_eq!((last.header, last.first_number), (300, Some(5)));
        assert_eq!(last.numbers, model::NumberStyle::LowerRoman);
        let fields = styles.running.iter().map(|d| d.styles.fields.values());
        let fields: Vec<_> = fields.flatten().copied().collect();
        assert_eq!(fields, [Field::Page(None), Field::PageCount]);
        assert_eq!(texts(&styles.running[1]), ["7"]);
    }

    #[test]
    fn fills_empty_paragraph() {
        let xml = edit(r#"<w:p w:rsidR="1"/>"#, 0, 0..0, "x");
        assert!(
            xml.contains(r#"<w:p w:rsidR="1"><w:r><w:t xml:space="preserve">x</w:t></w:r></w:p>"#)
        );
    }

    #[test]
    fn rejects_bad_input() {
        let deep = format!("{}{}", "<w:x>".repeat(300), "</w:x>".repeat(300));
        for body in [deep.as_str(), "<w:p>", "<w:p></w:r></w:p>"] {
            assert!(Docx::open(docx(body)).is_err());
        }
        assert!(Docx::open(b"not a zip".to_vec()).is_err());

        let file = Docx::open(docx("<w:p/>")).unwrap();
        let mut document = file.document().clone();
        let node = document.paragraphs()[0].id;
        document
            .apply(Op::ReplaceText {
                node,
                range: 0..0,
                text: "\u{1}".into(),
            })
            .unwrap();
        assert!(matches!(
            file.save(&document),
            Err(DocxError::InvalidCharacter(1))
        ));
    }

    #[test]
    fn lists_are_counted_and_formatted() {
        let numbering = r#"<w:numbering>
            <w:abstractNum w:abstractNumId="1">
            <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="upperRoman"/><w:pStyle w:val="H"/><w:lvlText w:val="%1."/><w:pPr><w:ind w:left="700" w:hanging="300"/></w:pPr><w:rPr><w:b/></w:rPr></w:lvl>
            <w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="ganada"/><w:isLgl/><w:lvlText w:val="%1.%2)"/><w:suff w:val="space"/><w:lvlJc w:val="right"/></w:lvl>
            <w:lvl w:ilvl="2"><w:start w:val="1"/><w:lvlRestart w:val="0"/><w:lvlText w:val="%3%"/></w:lvl></w:abstractNum>
            <w:abstractNum w:abstractNumId="2"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="&#xF0A7;"/><w:rPr><w:rFonts w:ascii="Wingdings"/></w:rPr></w:lvl></w:abstractNum>
            <w:num w:numId="1"><w:abstractNumId w:val="1"/></w:num>
            <w:num w:numId="2"><w:abstractNumId w:val="2"/></w:num>
            <w:num w:numId="3"><w:abstractNumId w:val="1"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="5"/></w:lvlOverride></w:num>
            </w:numbering>"#;
        let styles = r#"<w:styles>
            <w:style w:type="paragraph" w:styleId="H"><w:pPr><w:numPr><w:numId w:val="1"/></w:numPr><w:ind w:left="900"/></w:pPr></w:style>
            </w:styles>"#;
        let item = |list: u32, level: u32| {
            format!(
                r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="{level}"/><w:numId w:val="{list}"/></w:numPr></w:pPr></w:p>"#
            )
        };
        let styled = r#"<w:pPr><w:pStyle w:val="H"/>"#;
        let body = [
            format!("<w:p>{styled}</w:pPr><w:r><w:t>ab</w:t></w:r></w:p>"),
            [
                (1, 1),
                (1, 2),
                (1, 0),
                (1, 1),
                (1, 2),
                (2, 0),
                (3, 0),
                (1, 0),
                (9, 0),
            ]
            .map(|(list, level)| item(list, level))
            .concat(),
            format!(r#"<w:p>{styled}<w:numPr><w:numId w:val="0"/></w:numPr></w:pPr></w:p>"#),
        ]
        .concat();
        let document = format!("<w:document><w:body>{body}</w:body></w:document>");
        let file = Docx::open(zipped(&[
            ("_rels/.rels", RELS),
            ("word/document.xml", &document),
            (
                "word/_rels/document.xml.rels",
                r#"<Relationships><Relationship Type="x/styles" Target="styles.xml"/><Relationship Type="x/numbering" Target="numbering.xml"/></Relationships>"#,
            ),
            ("word/styles.xml", styles),
            ("word/numbering.xml", numbering),
        ]))
        .unwrap();
        let shown = |d: &Document| -> Vec<String> {
            let labels = d.labels();
            let label = |p: &&Paragraph| labels.get(&p.id).map_or("-".into(), |l| l.text.clone());
            d.paragraphs().iter().map(label).collect()
        };
        let mut d = file.document().clone();
        assert_eq!(
            shown(&d),
            [
                "I.", "1.1)", "1%", "II.", "2.1)", "2%", "▪", "V.", "VI.", "-", "-"
            ]
        );
        let (first, fourth) = (d.paragraphs()[0], d.paragraphs()[3]);
        assert_eq!(d.labels()[&first.id].format.bold, Some(true));
        // A style wins over its list, and the list wins when the paragraph names it.
        let indents = |p| {
            let layout = d.styles.layout(p);
            (layout.indent_left, layout.first_line)
        };
        assert_eq!(indents(first), (Some(900), Some(-300)));
        assert_eq!(indents(fourth), (Some(700), Some(-300)));

        // Both halves of a split paragraph count, also after saving.
        let split = Op::SplitParagraph {
            node: first.id,
            at: 1,
            new_node: NodeId(d.last_id().0 + 1),
        };
        d.apply(split).unwrap();
        assert_eq!(shown(&d)[..3], ["I.", "II.", "2.1)"]);
        let saved = Docx::open(file.save(&d).unwrap()).unwrap();
        assert_eq!(shown(saved.document()), shown(&d));
    }

    #[test]
    fn table_designs_format_rows_columns_and_text() {
        let styles = r#"<w:styles xmlns:w="w">
            <w:docDefaults><w:rPrDefault><w:rPr><w:sz w:val="22"/></w:rPr></w:rPrDefault></w:docDefaults>
            <w:style w:type="paragraph" w:styleId="P"><w:rPr><w:color w:val="00FF00"/></w:rPr></w:style>
            <w:style w:type="table" w:styleId="Base"><w:rPr><w:sz w:val="18"/></w:rPr>
            <w:tblStylePr w:type="firstRow"><w:rPr><w:b/></w:rPr><w:tcPr><w:shd w:fill="111111"/></w:tcPr></w:tblStylePr></w:style>
            <w:style w:type="table" w:styleId="D"><w:basedOn w:val="Base"/>
            <w:tblPr><w:tblStyleRowBandSize w:val="1"/><w:tblBorders><w:insideV w:val="single" w:sz="4"/></w:tblBorders></w:tblPr>
            <w:tblStylePr w:type="firstRow"><w:rPr><w:color w:val="FFFFFF"/></w:rPr><w:tcPr><w:tcBorders><w:bottom w:val="single" w:sz="8"/><w:insideV w:val="nil"/></w:tcBorders></w:tcPr></w:tblStylePr>
            <w:tblStylePr w:type="firstCol"><w:rPr><w:i/></w:rPr></w:tblStylePr>
            <w:tblStylePr w:type="band1Horz"><w:tcPr><w:shd w:fill="222222"/></w:tcPr></w:tblStylePr></w:style>
            </w:styles>"#;
        let cell = |properties: &str| {
            format!("<w:tc><w:p>{properties}<w:r><w:t>a</w:t></w:r></w:p></w:tc>")
        };
        let row = format!(
            "<w:tr>{}{}</w:tr>",
            cell(""),
            cell(r#"<w:pPr><w:pStyle w:val="P"/></w:pPr>"#)
        );
        let look = |look: &str| {
            let xml = format!(
                r#"<w:document><w:body><w:tbl><w:tblPr><w:tblStyle w:val="D"/>{look}</w:tblPr>{}</w:tbl></w:body></w:document>"#,
                row.repeat(3)
            );
            read(&xml, sheet(styles), Numbering::default(), Images::new()).unwrap()
        };
        let fills = |d: &Document| -> Vec<Option<u32>> {
            let Block::Table(table) = &*d.blocks[0] else {
                unreachable!();
            };
            table.rows.iter().map(|r| r.cells[1].fill).collect()
        };
        // First row, first column and no column bands.
        let d = look(r#"<w:tblLook w:val="04A0"/>"#);
        assert_eq!(fills(&d), [Some(0x111111), Some(0x222222), None]);
        let text = |i: usize| {
            let f = d.styles.resolve(d.paragraphs()[i], &RunFormat::default());
            (f.bold, f.italic, f.color, f.half_points)
        };
        let on = Some(true);
        assert_eq!(text(0), (on, on, Some(0xFFFFFF), Some(18)));
        // The paragraph style wins over the table style.
        assert_eq!(text(1), (on, None, Some(0x00FF00), Some(18)));
        assert_eq!(text(2), (None, on, None, Some(18)));
        let Block::Table(table) = &*d.blocks[0] else {
            unreachable!();
        };
        let widths = |r: usize| {
            let borders = table.rows[r].cells[0].borders;
            [borders.right, borders.bottom].map(|b| b.map(|b| b.width))
        };
        assert_eq!(widths(0), [None, Some(100)]);
        assert_eq!(widths(1), [Some(50), None]);
        // The attributes win over the bits.
        let d = look(r#"<w:tblLook w:val="04A0" w:firstRow="0"/>"#);
        assert_eq!(fills(&d), [Some(0x222222), None, Some(0x222222)]);
        let d = look(r#"<w:tblLook w:val="0600"/>"#);
        assert_eq!(fills(&d), [None; 3]);
    }

    #[test]
    fn cells_take_the_format_of_their_table() {
        let styles = r#"<w:styles xmlns:w="w">
            <w:docDefaults><w:pPrDefault><w:pPr><w:spacing w:after="160" w:line="259"/></w:pPr></w:pPrDefault></w:docDefaults>
            <w:style w:type="paragraph" w:default="1" w:styleId="N"/>
            <w:style w:type="paragraph" w:styleId="P"><w:pPr><w:spacing w:after="40"/></w:pPr></w:style>
            <w:style w:type="table" w:default="1" w:styleId="T"><w:tblPr><w:tblCellMar><w:left w:w="50"/></w:tblCellMar></w:tblPr></w:style>
            <w:style w:type="table" w:styleId="G"><w:basedOn w:val="T"/><w:pPr><w:spacing w:after="0"/></w:pPr>
            <w:tblPr><w:tblBorders><w:top w:val="single" w:sz="8" w:color="FF0000"/><w:insideV w:val="single" w:sz="4" w:color="auto"/></w:tblBorders></w:tblPr></w:style>
            </w:styles>"#;
        let xml = r#"<w:document><w:body><w:tbl><w:tblPr><w:tblStyle w:val="G"/></w:tblPr><w:tr><w:trPr><w:trHeight w:val="600"/></w:trPr>
            <w:tc><w:tcPr><w:tcBorders><w:top w:val="nil"/></w:tcBorders><w:shd w:val="clear" w:fill="D9E2F3"/><w:vAlign w:val="center"/></w:tcPr><w:p/></w:tc>
            <w:tc><w:p><w:pPr><w:pStyle w:val="P"/></w:pPr></w:p></w:tc></w:tr></w:tbl><w:p/></w:body></w:document>"#;
        let d = read(xml, sheet(styles), Numbering::default(), Images::new()).unwrap();
        let Block::Table(table) = &*d.blocks[0] else {
            unreachable!();
        };
        // The top border of the second cell is 1 pt wide, half of it counts.
        assert_eq!(table.rows[0].height, 610);
        let border = |width, color| Some(model::Border { width, color });
        let [a, b] = &table.rows[0].cells[..] else {
            unreachable!();
        };
        assert_eq!((a.borders.top, a.borders.left), (None, None));
        assert_eq!(
            (a.borders.right, b.borders.left),
            (border(50, 0), border(50, 0))
        );
        assert_eq!(
            (b.borders.top, b.borders.right),
            (border(100, 0xFF0000), None)
        );
        assert_eq!(
            (a.fill, a.align, b.fill),
            (Some(0xD9E2F3), model::CellAlign::Center, None)
        );
        assert_eq!((a.margins.left, a.margins.right), (50, 108));
        // The table style wins over the defaults only.
        let after = d
            .paragraphs()
            .into_iter()
            .map(|p| d.styles.layout(p).space_after);
        assert!(after.eq([Some(0), Some(40), Some(160)]));
    }
}
