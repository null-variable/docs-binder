//! HWPX reader and patch writer. Saving rewrites only the paragraphs that changed and adds the
//! formats they need to the header.

mod header;
mod ole;

use std::{collections::BTreeMap, ops::Range, sync::Arc};

use codec_opc::{
    OpcError, Package,
    xml::{self, Element, XmlError},
};
use header::{Formats, Header, color, local, number_style, opening, with_attribute};
use model::{
    Align, Block, Border, Cell, CellAlign, CellMargins, CharFormat, Document, Equation, Field,
    Filling, Float, Gradient, Image, Inline, ListItem, NodeId, OBJECT, OpaqueKind, Origin, Outline,
    PageChange, Paragraph, ParagraphFormat, Part, Profile, Row, RunFormat, Running, Section,
    Shadow, Shape, Spot, Styles, Table, Tip, TipKind, Wrap,
};
use quick_xml::escape::partial_escape;

const PREVIEW: &str = "Preview/PrvText.txt";
/// HWP units (1/100 pt) in a twip.
const TWIP: u32 = 5;
const MAX_COLUMNS: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum HwpxError {
    #[error(transparent)]
    Package(#[from] OpcError),
    #[error(transparent)]
    Xml(#[from] XmlError),
    #[error("invalid document: {0}")]
    Malformed(&'static str),
    #[error("the document is protected with a password")]
    Encrypted,
    #[error("text contains the character U+{0:04X}, which XML cannot store")]
    InvalidCharacter(u32),
}

/// Whether the content is a HWPX file, whatever its name says.
pub fn is_hwpx(bytes: Vec<u8>) -> bool {
    let kind = Package::open(bytes).and_then(|mut p| p.part("mimetype"));
    kind.is_ok_and(|kind| kind.trim() == "application/hwp+zip")
}

/// An opened file: the original package plus what is needed to patch it.
pub struct Hwpx {
    package: Package,
    header_part: String,
    header: Header,
    /// All sections after each other, so that a position is unique in the document.
    xml: String,
    sections: Vec<SectionPart>,
    sources: Sources,
    original: Document,
}

struct SectionPart {
    name: String,
    range: Range<usize>,
    /// Page setup in the first paragraph, which has to stay in the first paragraph.
    setup: Option<Range<usize>>,
}

/// What the model does not keep about the source.
#[derive(Default)]
struct Sources {
    /// Character format ids by the start of the run.
    chars: BTreeMap<usize, String>,
    /// Tabs by the start of their run.
    tabs: BTreeMap<usize, Vec<Range<usize>>>,
    /// The run around uninterpreted content by its start, and whether it was inside of `t`.
    owners: BTreeMap<usize, (usize, bool)>,
}

/// Splits `hp:p` into prefix (with colon) and local name.
fn split(name: &str) -> (&str, &str) {
    name.split_at(name.find(':').map_or(0, |i| i + 1))
}

fn shift(e: &mut Element, by: usize) {
    for range in [&mut e.span, &mut e.content] {
        *range = range.start + by..range.end + by;
    }
    e.children.iter_mut().for_each(|c| shift(c, by));
}

fn child<'e, 'x>(e: &'e Element<'x>, name: &str) -> Option<&'e Element<'x>> {
    e.children.iter().find(|c| local(c) == name)
}

/// Where an object floats, if it does, and its width and height in twips.
type Frame = (Option<Float>, u32, u32);

/// A quarter of an ellipse around the first point, from the second to the third.
fn arc([center, from, to]: [(i32, i32); 3], kind: Option<&str>) -> Outline {
    const STEPS: u32 = 32;
    let at = |i: u32| {
        let (sin, cos) = (f64::from(i) * std::f64::consts::FRAC_PI_2 / f64::from(STEPS)).sin_cos();
        let place = |c: i32, a: i32, b: i32| {
            let [c, a, b] = [c, a, b].map(f64::from);
            (c + (a - c) * cos + (b - c) * sin).round() as i32
        };
        (place(center.0, from.0, to.0), place(center.1, from.1, to.1))
    };
    let mut points: Vec<_> = (0..=STEPS).map(at).collect();
    if kind == Some("PIE") {
        points.push(center);
    }
    Outline::Corners {
        points,
        is_closed: matches!(kind, Some("PIE" | "CHORD")),
    }
}

/// A shape without a filling, a line or text.
fn plain(outline: Outline) -> Shape {
    Shape {
        outline,
        fill: None,
        gradient: None,
        picture: None,
        line: None,
        dashes: Vec::new(),
        tips: [None; 2],
        shadow: None,
        text: None,
        align: CellAlign::Top,
        margins: CellMargins::default(),
        parts: Vec::new(),
        equation: None,
    }
}

fn grouped(id: usize, (float, width, height): Frame, parts: Vec<Part>) -> Image {
    let outline = Outline::Corners {
        points: Vec::new(),
        is_closed: false,
    };
    Image {
        id,
        width,
        height,
        crop: [0; 4],
        float,
        room: [0; 4],
        contour: Vec::new(),
        data: Arc::default(),
        shape: Some(Shape {
            parts,
            ..plain(outline)
        }),
    }
}

/// Rounds the corners of a rectangle of this size. `ratio` is the radius in percent of the shorter side.
// shortcut: the ratio follows the format description, compare with Hangul when a sample has round corners
fn rounded(points: &[(i32, i32)], (width, height): (f64, f64), ratio: u32) -> Vec<(i32, i32)> {
    const STEPS: u32 = 8;
    let radius = width.min(height) * f64::from(ratio.min(50)) / 100.;
    let count = points.len();
    let mut out = Vec::new();
    for (i, &(x, y)) in points.iter().enumerate() {
        // From the corner to where its arc meets the side to another one.
        let toward = |other: (i32, i32)| {
            let (dx, dy) = (f64::from(other.0 - x), f64::from(other.1 - y));
            let length = (dx / 21600. * width).hypot(dy / 21600. * height);
            let part = if length > 0. { radius / length } else { 0. };
            (dx * part, dy * part)
        };
        let before = toward(points[(i + count - 1) % count]);
        let after = toward(points[(i + 1) % count]);
        for step in 0..=STEPS {
            let turn = f64::from(step) * std::f64::consts::FRAC_PI_2 / f64::from(STEPS);
            let (a, b) = (1. - turn.sin(), 1. - turn.cos());
            let place = |v: i32, a: f64, b: f64| (f64::from(v) + a + b).round() as i32;
            out.push((
                place(x, a * before.0, b * after.0),
                place(y, a * before.1, b * after.1),
            ));
        }
    }
    out
}

/// The box around a turned, scaled and moved area: left, top, width and height.
fn bounds([a, b, c, d, e, f]: [f64; 6], (width, height): (f64, f64)) -> [f64; 4] {
    let side = |x: f64, y: f64, start: f64| (start + x.min(0.) + y.min(0.), x.abs() + y.abs());
    let (left, across) = side(a * width, b * height, c);
    let (top, down) = side(d * width, e * height, f);
    [left, top, across, down]
}

/// Points along a curve through these, where `straight` tells which parts are lines.
/// Found by comparing with the sizes that Hangul stores for curves.
fn curve(points: &[(i32, i32)], straight: &[bool]) -> Vec<(i32, i32)> {
    const STEPS: u32 = 16;
    let last = points.len().saturating_sub(1);
    if last < 2 {
        return points.to_vec();
    }
    let is_closed = points[0] == points[last];
    let along = |axis: fn(&(i32, i32)) -> i32| {
        let p: Vec<_> = points.iter().map(|p| f64::from(axis(p))).collect();
        let mut slopes = vec![0.; p.len()];
        for i in 1..last {
            slopes[i] = (p[i + 1] - p[i - 1]) / 2.;
        }
        if is_closed {
            slopes[0] = (p[1] - p[last - 1]) / 2.;
            slopes[last] = slopes[0];
        } else {
            // The ends are not bent.
            slopes[0] = (3. * (p[1] - p[0]) - slopes[1]) / 2.;
            slopes[last] = (3. * (p[last] - p[last - 1]) - slopes[last - 1]) / 2.;
        }
        move |i: usize, t: f64| {
            let (a, b) = (p[i], p[i + 1]);
            let (from, to) = (slopes[i], slopes[i + 1]);
            let bend = 3. * (b - a) - 2. * from - to;
            let twist = 2. * (a - b) + from + to;
            (a + t * (from + t * (bend + t * twist))).round() as i32
        }
    };
    let (x, y) = (along(|p| p.0), along(|p| p.1));
    let mut out = vec![points[0]];
    for i in 0..last {
        if straight.get(i) != Some(&true) {
            let steps = (1..STEPS).map(|step| f64::from(step) / f64::from(STEPS));
            out.extend(steps.map(|t| (x(i, t), y(i, t))));
        }
        out.push(points[i + 1]);
    }
    out
}

fn number(xml: &str, e: Option<&Element>, name: &str) -> Result<Option<u32>, HwpxError> {
    let value = e.map(|e| e.attr(xml, name)).transpose()?.flatten();
    Ok(value.and_then(|v| v.parse().ok()))
}

/// Names of the parts of a package.
struct Parts {
    header: String,
    /// In reading order.
    sections: Vec<String>,
    /// All parts by their id.
    items: BTreeMap<String, String>,
}

fn parts(package: &mut Package) -> Result<Parts, HwpxError> {
    if let Ok(manifest) = package.part("META-INF/manifest.xml")
        && manifest.contains("encryption-data")
    {
        return Err(HwpxError::Encrypted);
    }
    let container = package.part("META-INF/container.xml")?;
    let root = xml::parse(&container)?;
    let mut index = None;
    for file in child(&root, "rootfiles").map_or(&[][..], |f| &f.children) {
        if file.attr(&container, "media-type")?.as_deref() == Some("application/hwpml-package+xml")
        {
            index = file.attr(&container, "full-path")?;
        }
    }
    let index = index.unwrap_or_else(|| "Contents/content.hpf".into());
    let xml = package.part(&index)?;
    let root = xml::parse(&xml)?;
    let mut items = BTreeMap::new();
    for item in child(&root, "manifest").map_or(&[][..], |m| &m.children) {
        if let (Some(id), Some(href)) = (item.attr(&xml, "id")?, item.attr(&xml, "href")?) {
            items.insert(id, href);
        }
    }
    let file = |href: &str| href.rsplit('/').next().unwrap_or_default().to_owned();
    let mut sections = Vec::new();
    for item in child(&root, "spine").map_or(&[][..], |s| &s.children) {
        let href = item.attr(&xml, "idref")?.and_then(|id| items.get(&id));
        sections.extend(href.filter(|h| file(h).starts_with("section")).cloned());
    }
    let header = items.values().find(|h| file(h) == "header.xml").cloned();
    let header = header.ok_or(HwpxError::Malformed("the document has no header"))?;
    if sections.is_empty() {
        return Err(HwpxError::Malformed("the document has no sections"));
    }
    Ok(Parts {
        header,
        sections,
        items,
    })
}

impl Hwpx {
    pub fn open(bytes: Vec<u8>) -> Result<Self, HwpxError> {
        let mut package = Package::open(bytes)?;
        let Parts {
            header: header_part,
            sections: names,
            items,
        } = parts(&mut package)?;
        let binaries = items.into_iter().filter(|(_, h)| h.starts_with("BinData/"));
        // A missing file only leaves its image blank.
        let read = |(id, href): (String, String)| Some((id, package.bytes(&href).ok()?.into()));
        let images = binaries.filter_map(read).collect();
        let header = Header::read(package.part(&header_part)?)?;
        let mut xml = String::new();
        let mut sections = Vec::new();
        for name in names {
            let start = xml.len();
            xml.push_str(&package.part(&name)?);
            sections.push(SectionPart {
                name,
                range: start..xml.len(),
                setup: None,
            });
        }

        let mut reader = Reader {
            xml: &xml,
            header: &header,
            next_id: 0,
            styles: Styles {
                profile: Profile::Hwp,
                ..Styles::default()
            },
            sources: Sources::default(),
            page: Section::default(),
            running: Vec::new(),
            plain: Styles::default(),
            is_running: false,
            change: PageChange::default(),
            outline: String::new(),
            setup: None,
            images,
        };
        reader.styles.lists = header.lists.clone();
        for (id, char) in &header.styles {
            if let Some(format) = header.chars.get(char) {
                reader.styles.paragraphs.insert(id.clone(), format.clone());
            }
        }
        reader.plain = reader.styles.clone();
        let mut blocks = Vec::new();
        let count = sections.len();
        for (i, section) in sections.iter_mut().enumerate() {
            let mut root = xml::parse(&xml[section.range.clone()])?;
            if local(&root) != "sec" {
                return Err(HwpxError::Malformed("a section has other content"));
            }
            shift(&mut root, section.range.start);
            section.setup = reader.section(&root, i + 1 == count, &mut blocks)?;
        }
        reader.styles.running = reader.running;
        let original = Document {
            version: 0,
            blocks,
            styles: Arc::new(reader.styles),
        };
        let sources = reader.sources;
        Ok(Self {
            package,
            header_part,
            header,
            xml,
            sections,
            sources,
            original,
        })
    }

    pub fn document(&self) -> &Document {
        &self.original
    }

    /// Returns the file with the edits of `document` applied.
    // shortcut: `PrvImage.png` keeps showing the first page as it was, draw it again when saving can use the rasterizer
    pub fn save(&self, document: &Document) -> Result<Vec<u8>, HwpxError> {
        let mut current: BTreeMap<usize, Vec<&Paragraph>> = BTreeMap::new();
        for p in document.paragraphs() {
            current.entry(p.source.start).or_default().push(p);
        }
        let original = self.original.paragraphs().into_iter();
        let mut writer = Writer {
            file: self,
            original: original.map(|p| (p.source.start, p)).collect(),
            current,
            formats: Formats::new(&self.header)?,
            tabs: BTreeMap::new(),
        };
        let mut parts = BTreeMap::new();
        for section in &self.sections {
            let mut out = String::with_capacity(section.range.len());
            writer.copy(section.range.clone(), section.setup.clone(), &mut out)?;
            if out != self.xml[section.range.clone()] {
                parts.insert(section.name.clone(), Some(out));
            }
        }
        if parts.is_empty() {
            return Ok(self.package.patched(&parts)?);
        }
        if let Some(header) = writer.formats.finish()? {
            parts.insert(self.header_part.clone(), Some(header));
        }
        let mut preview = String::new();
        for p in document.paragraphs() {
            if preview.len() > 2000 {
                break;
            }
            preview.extend(p.text().chars().filter(|c| *c != OBJECT).take(1000));
            preview.push_str("\r\n");
        }
        parts.insert(PREVIEW.into(), Some(preview));
        Ok(self.package.patched(&parts)?)
    }
}

struct Reader<'a> {
    xml: &'a str,
    header: &'a Header,
    next_id: u64,
    styles: Styles,
    sources: Sources,
    /// Page setup that was read last.
    page: Section,
    /// Headers and footers read so far.
    running: Vec<Arc<Document>>,
    /// The styles without anything that belongs to a place in the text.
    plain: Styles,
    /// A header, a footer or the text of a shape is being read.
    is_running: bool,
    /// What the paragraph that is being read changes about its page.
    change: PageChange,
    /// The numbering that outlines of the section use.
    outline: String,
    setup: Option<Range<usize>>,
    /// Files of the package by their id.
    images: BTreeMap<String, Arc<[u8]>>,
}

impl Reader<'_> {
    fn id(&mut self) -> NodeId {
        self.next_id += 1;
        NodeId(self.next_id)
    }

    /// Adds the blocks of a section and returns where its page setup is.
    fn section(
        &mut self,
        root: &Element,
        is_last: bool,
        blocks: &mut Vec<Arc<Block>>,
    ) -> Result<Option<Range<usize>>, HwpxError> {
        let paragraphs = root.children.iter().filter(|c| local(c) == "p");
        let paragraphs: Vec<_> = paragraphs.collect();
        let mut setup = None;
        let mut page = self.page;
        for (i, p) in paragraphs.iter().enumerate() {
            let ends_section = !is_last && i + 1 == paragraphs.len();
            self.setup = None;
            let new = self.paragraph(p, root.content.start, ends_section)?;
            if i == 0 {
                page = self.page;
            }
            let start = p.span.start;
            let is_kept =
                |b: &Arc<Block>| matches!(&**b, Block::Paragraph(p) if p.source.start == start);
            if i == 0 && new.iter().any(is_kept) {
                setup = self.setup.take();
            }
            if ends_section {
                self.styles.sections.insert(start, page);
            }
            blocks.extend(new);
        }
        if is_last {
            self.styles.last_section = page;
        }
        Ok(setup)
    }

    /// Reads paragraphs that are not part of the text into a document of their own.
    fn separate(&mut self, list: &Element) -> Result<Document, HwpxError> {
        let plain = Styles {
            default_tab: self.styles.default_tab,
            ..self.plain.clone()
        };
        let text = std::mem::replace(&mut self.styles, plain);
        let was_running = std::mem::replace(&mut self.is_running, true);
        let mut blocks = Vec::new();
        for p in list.children.iter().filter(|c| local(c) == "p") {
            blocks.extend(self.paragraph(p, list.content.start, false)?);
        }
        self.is_running = was_running;
        let styles = std::mem::replace(&mut self.styles, text);
        Ok(Document {
            version: 0,
            blocks,
            styles: Arc::new(styles),
        })
    }

    /// Reads a header (0) or a footer (1), which stands from its page on until another is set.
    fn running(&mut self, e: &Element, side: usize) -> Result<(), HwpxError> {
        let Some(list) = child(e, "subList") else {
            return Ok(());
        };
        let kind = e.attr(self.xml, "applyPageType")?;
        let text = self.separate(list)?;
        let place = self.running.len();
        let align = match list.attr(self.xml, "vertAlign")?.as_deref() {
            Some("TOP") => Some(CellAlign::Top),
            Some("CENTER") => Some(CellAlign::Center),
            Some("BOTTOM") => Some(CellAlign::Bottom),
            _ => None,
        };
        if let Some(align) = align {
            self.styles.running_aligns.insert(place, align);
        }
        self.running.push(Arc::new(text));
        let running = match side {
            0 => &mut self.page.headers,
            _ => &mut self.page.footers,
        };
        if kind.as_deref() != Some("ODD") {
            running.even = Some(place);
        }
        if kind.as_deref() != Some("EVEN") {
            running.odd = Some(place);
        }
        self.change.section = Some(self.page);
        Ok(())
    }

    /// Reads the page number that stands on pages without a header or a footer, from its page on.
    // shortcut: it stands where the header or the footer does, compare with Hangul when a sample shows its place
    fn page_number(&mut self, e: &Element) -> Result<(), HwpxError> {
        let place = e.attr(self.xml, "pos")?.unwrap_or_default();
        self.page.page_numbers = Default::default();
        // Even and odd pages.
        let aligns = match place.as_str() {
            "TOP_LEFT" | "BOTTOM_LEFT" => [Align::Left; 2],
            "TOP_CENTER" | "BOTTOM_CENTER" => [Align::Center; 2],
            "TOP_RIGHT" | "BOTTOM_RIGHT" => [Align::Right; 2],
            "OUTSIDE_TOP" | "OUTSIDE_BOTTOM" => [Align::Left, Align::Right],
            "INSIDE_TOP" | "INSIDE_BOTTOM" => [Align::Right, Align::Left],
            _ => {
                self.change.section = Some(self.page);
                return Ok(());
            }
        };
        let numbers = number_style(e.attr(self.xml, "formatType")?.as_deref());
        let side = e.attr(self.xml, "sideChar")?.unwrap_or_default();
        let (before, after) = match side.trim() {
            "" => Default::default(),
            side => (format!("{side} "), format!(" {side}")),
        };
        let source = e.span.clone();
        let text = |text: String| Inline::Text {
            text,
            format: RunFormat::default(),
        };
        let mark = |kind| Inline::Opaque {
            source: source.clone(),
            kind,
        };
        let [even, odd] = aligns.map(|align| {
            let paragraph = Paragraph {
                id: self.id(),
                style: self.header.page_number.clone(),
                inlines: vec![
                    text(before.clone()),
                    mark(OpaqueKind::Open),
                    text("1".into()),
                    mark(OpaqueKind::Close),
                    text(after.clone()),
                ],
                source: source.clone(),
                parent: source.start,
                ends_section: false,
                format: ParagraphFormat {
                    align: Some(align),
                    ..ParagraphFormat::default()
                },
            };
            let mut styles = self.plain.clone();
            let field = Field::Page(Some(numbers));
            styles.fields.insert(source.start, field);
            self.running.push(Arc::new(Document {
                version: 0,
                blocks: vec![Arc::new(Block::Paragraph(paragraph))],
                styles: Arc::new(styles),
            }));
            Some(self.running.len() - 1)
        });
        let first = None;
        let is_bottom = place.contains("BOTTOM");
        self.page.page_numbers[usize::from(is_bottom)] = Running { first, even, odd };
        self.change.section = Some(self.page);
        Ok(())
    }

    /// The page number or count that a control shows.
    fn field(&self, number: &Element) -> Result<Option<Field>, HwpxError> {
        Ok(match number.attr(self.xml, "numType")?.as_deref() {
            Some("PAGE") => {
                let format = child(number, "autoNumFormat");
                let style = format.map(|f| f.attr(self.xml, "type")).transpose()?;
                let style = number_style(style.flatten().as_deref());
                Some(Field::Page(Some(style)))
            }
            Some("TOTAL_PAGE") => Some(Field::PageCount),
            _ => None,
        })
    }

    /// A paragraph and the tables in it. One that holds nothing but tables is left out.
    // shortcut: tables stand below the text of their paragraph, place them in the line when a document shows it
    fn paragraph(
        &mut self,
        e: &Element,
        parent: usize,
        ends_section: bool,
    ) -> Result<Vec<Arc<Block>>, HwpxError> {
        let id = self.id();
        let mut inlines = Vec::new();
        let mut blocks = Vec::new();
        let around = std::mem::take(&mut self.change);
        for child in &e.children {
            match local(child) {
                "run" => self.run(child, &mut inlines, &mut blocks)?,
                // Hangul lays out lines again when their positions are missing.
                "linesegarray" => {}
                _ => inlines.push(Inline::Opaque {
                    source: child.span.clone(),
                    kind: OpaqueKind::Hidden,
                }),
            }
        }
        let breaks = e.attr(self.xml, "pageBreak")?.as_deref() == Some("1");
        let is_empty = inlines.iter().all(|i| i.len() == 0);
        let is_left_out = is_empty && !blocks.is_empty() && !breaks && !ends_section;
        let change = std::mem::replace(&mut self.change, around);
        if change != PageChange::default() {
            let shown = match blocks.first().map(|b| &**b) {
                Some(Block::Table(t)) if is_left_out => t.id,
                _ => id,
            };
            self.styles.page_changes.insert(shown, change);
            let first = inlines.iter().find_map(|i| match i {
                Inline::Opaque { source, .. } => Some(source.start),
                Inline::Text { .. } => None,
            });
            if let Some(at) = first.filter(|_| !is_left_out) {
                self.styles.page_marks.insert(at, id);
            }
        }
        if is_left_out {
            return Ok(blocks);
        }
        let start = e.span.start;
        if breaks {
            self.styles.breaks_before.insert(start);
        }
        let format = e.attr(self.xml, "paraPrIDRef")?;
        let format = format.unwrap_or_default();
        if let Some(heading) = self.header.headings.get(&format) {
            let list = match heading.kind.as_str() {
                "OUTLINE" => &self.outline,
                _ => &heading.list,
            };
            let list = (heading.kind.clone(), list.clone());
            // shortcut: a label keeps the format its text had in the file, take it from the model when that shows up
            let run = e.children.iter().find(|c| local(c) == "run");
            let char = run.map(|r| r.attr(self.xml, "charPrIDRef")).transpose()?;
            let char = char.flatten().and_then(|id| self.header.chars.get(&id));
            if let Some(list) = self.header.list_ids.get(&list) {
                let item = ListItem {
                    list: *list,
                    level: heading.level,
                    format: char.cloned().unwrap_or_default(),
                };
                self.styles.list_items.insert(start, item);
            }
        }
        if let Some(format) = self.header.paragraphs.get(&format) {
            self.styles.own_layouts.insert(start, format.clone());
        }
        let paragraph = Arc::new(Block::Paragraph(Paragraph {
            id,
            style: e.attr(self.xml, "styleIDRef")?,
            inlines,
            source: e.span.clone(),
            parent,
            ends_section,
            format: ParagraphFormat::default(),
        }));
        // Blocks after the one that ends a section would belong to the next section.
        let at = if ends_section { blocks.len() } else { 0 };
        blocks.insert(at, paragraph);
        Ok(blocks)
    }

    /// The place of a floating picture, if it is one that can be shown.
    fn float(&self, pic: &Element) -> Result<Option<Float>, HwpxError> {
        let Some(pos) = child(pic, "pos") else {
            return Ok(None);
        };
        let margin = |name| number(self.xml, child(pic, "outMargin"), name);
        let side = |from, align, offset, before| -> Result<Option<(Origin, Spot)>, HwpxError> {
            let origin = match pos.attr(self.xml, from)?.as_deref() {
                Some("PAPER") => Origin::Page,
                Some("PAGE") => Origin::Margins,
                Some("COLUMN" | "PARA") => Origin::Paragraph,
                _ => return Ok(None),
            };
            // Offsets to the left or up may be stored as large unsigned numbers.
            let offset = pos.attr(self.xml, offset)?;
            let offset = offset.and_then(|v| v.parse::<i64>().ok()).unwrap_or(0) as i32;
            let spot = match pos.attr(self.xml, align)?.as_deref() {
                // shortcut: offsets and margins from the center or the end are left out, add them when a document has some
                Some("CENTER") => Spot::Center,
                Some("RIGHT" | "BOTTOM" | "OUTSIDE") => Spot::End,
                // The margin belongs to what is placed there.
                _ => {
                    let before = margin(before)?.unwrap_or(0).min(i32::MAX as u32) as i32;
                    Spot::Offset(offset.saturating_add(before) / TWIP as i32)
                }
            };
            Ok(Some((origin, spot)))
        };
        let x = side("horzRelTo", "horzAlign", "horzOffset", "left")?;
        let y = side("vertRelTo", "vertAlign", "vertOffset", "top")?;
        let (Some(x), Some(y)) = (x, y) else {
            return Ok(None);
        };
        let room = |v: Option<u32>| v.unwrap_or(0) / TWIP;
        let wrap = match (pic.attr(self.xml, "textWrap")?.as_deref(), y.0) {
            (Some("BEHIND_TEXT"), _) => Wrap::Behind,
            (Some("IN_FRONT_OF_TEXT"), _) => Wrap::InFront,
            (kind, origin) => {
                let (above, below) = (room(margin("top")?), room(margin("bottom")?));
                if matches!(kind, Some("SQUARE" | "TIGHT" | "THROUGH")) {
                    let (right, left) = (room(margin("right")?), room(margin("left")?));
                    // Room wider than any page keeps text off that side.
                    let flow = pic.attr(self.xml, "textFlow")?;
                    let (right, left) = match flow.as_deref() {
                        Some("LEFT_ONLY") => (31680, left),
                        Some("RIGHT_ONLY") => (right, 31680),
                        _ => (right, left),
                    };
                    let sides = [above, right, below, left];
                    match flow.as_deref() {
                        Some("LARGEST_ONLY") => Wrap::AroundWidest(sides),
                        _ => Wrap::Around(sides),
                    }
                } else if origin == Origin::Paragraph {
                    Wrap::Below(above, below)
                } else {
                    // As wide as any page, so that no text goes next to it.
                    Wrap::Around([above, 31680, below, 31680])
                }
            }
        };
        Ok(Some(Float { x, y, wrap }))
    }

    /// The place and size of an object, if it is in a place that can be shown.
    fn frame(&self, e: &Element) -> Result<Option<Frame>, HwpxError> {
        let float = match number(self.xml, child(e, "pos"), "treatAsChar")? {
            Some(1) => None,
            _ => match self.float(e)? {
                Some(float) => Some(float),
                None => return Ok(None),
            },
        };
        let sz = child(e, "sz");
        let page = &self.page;
        // shortcut: in cells and columns, too, the width counts from the page, use theirs when a document has some
        let inner = page.width.saturating_sub(page.left + page.right);
        let across = [
            ("PAPER", page.width),
            ("PAGE", inner),
            ("COLUMN", inner),
            ("PARA", inner),
        ];
        let high = page.height.saturating_sub(page.top + page.bottom);
        let down = [("PAPER", page.height), ("PAGE", high)];
        let size = |name, from, areas: &[(&str, u32)]| -> Result<Option<u32>, HwpxError> {
            let from = sz.map(|e| e.attr(self.xml, from)).transpose()?.flatten();
            let area = areas
                .iter()
                .find(|(name, _)| Some(*name) == from.as_deref());
            Ok(number(self.xml, sz, name)?.map(|v| match area {
                // In 1/100 percent.
                Some((_, whole)) => (u64::from(*whole) * u64::from(v.min(100_000)) / 10_000) as u32,
                None => v / TWIP,
            }))
        };
        let width = size("width", "widthRelTo", &across)?;
        let height = size("height", "heightRelTo", &down)?;
        Ok(width
            .zip(height)
            .map(|(width, height)| (float, width, height)))
    }

    /// What is drawn for an object, if that is known.
    fn object(&mut self, e: &Element, frame: Frame) -> Result<Option<Image>, HwpxError> {
        match local(e) {
            "pic" => self.image(e, frame),
            "container" => self.group(e, frame).map(Some),
            "video" => self.video(e, frame),
            "ole" => {
                let id = e.attr(self.xml, "binaryItemIDRef")?;
                let object = id.and_then(|id| self.images.get(&id));
                Ok(object.and_then(|o| ole::preview(o)).map(|data| Image {
                    data: data.into(),
                    shape: None,
                    ..grouped(e.span.start, frame, Vec::new())
                }))
            }
            "rect" | "ellipse" | "line" | "connectLine" | "polygon" | "curve" | "arc" => {
                self.shape(e, frame).map(Some)
            }
            "equation" => {
                let mut image = grouped(e.span.start, frame, Vec::new());
                let script = child(e, "script").map(|s| s.text(self.xml)).transpose()?;
                let ink = e.attr(self.xml, "textColor")?;
                if let Some(shape) = &mut image.shape {
                    shape.equation = Some(Equation {
                        script: script.unwrap_or_default(),
                        size: number(self.xml, Some(e), "baseUnit")?.unwrap_or(1000),
                        color: ink.and_then(|v| color(&v)).unwrap_or(0),
                        baseline: number(self.xml, Some(e), "baseLine")?.unwrap_or(85),
                    });
                }
                Ok(Some(image))
            }
            // shortcut: text art stays blank, read it when it can be drawn
            _ => Ok(None),
        }
    }

    fn group(&mut self, e: &Element, frame: Frame) -> Result<Image, HwpxError> {
        let mut parts = Vec::new();
        self.parts(e, &mut parts)?;
        Ok(grouped(e.span.start, frame, parts))
    }

    /// The picture that stands for a video, with the button that Hangul draws on it.
    // shortcut: the button has the size it has in the one sample, compare when there are videos of other sizes
    fn video(&self, e: &Element, frame: Frame) -> Result<Option<Image>, HwpxError> {
        let id = e.attr(self.xml, "imageIDRef")?;
        let Some(data) = id.and_then(|id| self.images.get(&id)) else {
            return Ok(None);
        };
        let (_, width, height) = frame;
        let id = e.span.start;
        let poster = Image {
            data: data.clone(),
            shape: None,
            ..grouped(id, (None, width, height), Vec::new())
        };
        let ring = Shape {
            line: Some(Border {
                width: 250,
                color: 0xFF_FFFF,
            }),
            ..plain(Outline::Ellipse)
        };
        let triangle = Shape {
            fill: Some(0xFF_FFFF),
            ..plain(Outline::Corners {
                points: vec![(0, 0), (21600, 10800), (0, 21600)],
                is_closed: true,
            })
        };
        let middle = |whole: u32| i32::try_from(whole / 2).unwrap_or(i32::MAX);
        let (x, y) = (middle(width), middle(height));
        let part = |x, y, image| Part {
            x,
            y,
            image: Arc::new(image),
        };
        let drawn = |width, height, shape| Image {
            shape: Some(shape),
            ..grouped(id, (None, width, height), Vec::new())
        };
        let parts = vec![
            part(0, 0, poster),
            part(x - 420, y - 420, drawn(840, 840, ring)),
            part(x - 125, y - 215, drawn(400, 430, triangle)),
        ];
        Ok(Some(grouped(id, frame, parts)))
    }

    // shortcut: groups in groups are taken to be placed from the outermost one, compare with Hangul when a document has some
    fn parts(&mut self, group: &Element, out: &mut Vec<Part>) -> Result<(), HwpxError> {
        for e in &group.children {
            if local(e) == "container" {
                self.parts(e, out)?;
                continue;
            }
            let size = |name| number(self.xml, child(e, "orgSz"), name);
            let (Some(width), Some(height)) = (size("width")?, size("height")?) else {
                continue;
            };
            let size = (f64::from(width), f64::from(height));
            let [x, y, width, height] = bounds(self.matrix(e)?, size);
            let twip = f64::from(TWIP);
            let frame = (None, (width / twip) as u32, (height / twip) as u32);
            if let Some(image) = self.object(e, frame)? {
                out.push(Part {
                    x: (x / twip) as i32,
                    y: (y / twip) as i32,
                    image: Arc::new(image),
                });
            }
        }
        Ok(())
    }

    /// How an object is moved, scaled and turned: the product of its matrices.
    fn matrix(&self, e: &Element) -> Result<[f64; 6], HwpxError> {
        let mut all = [1., 0., 0., 0., 1., 0.];
        for m in child(e, "renderingInfo").map_or(&[][..], |i| &i.children) {
            let mut v = [0.; 6];
            for (v, name) in v.iter_mut().zip(["e1", "e2", "e3", "e4", "e5", "e6"]) {
                let value = m.attr(self.xml, name)?;
                *v = value.and_then(|v| v.parse().ok()).unwrap_or(0.);
            }
            let [a, b, c, d, e, f] = all;
            all = [
                a * v[0] + b * v[3],
                a * v[1] + b * v[4],
                a * v[2] + b * v[5] + c,
                d * v[0] + e * v[3],
                d * v[1] + e * v[4],
                d * v[2] + e * v[5] + f,
            ];
        }
        Ok(all)
    }

    /// The picture in a `pic`.
    // shortcut: turned pictures are drawn upright, turn them when a document shows it
    fn image(&self, pic: &Element, frame: Frame) -> Result<Option<Image>, HwpxError> {
        let number = |e: &str, name: &str| number(self.xml, child(pic, e), name);
        let (float, width, height) = frame;
        let id = child(pic, "img").map(|i| i.attr(self.xml, "binaryItemIDRef"));
        let data = id.transpose()?.flatten();
        let Some(data) = data.and_then(|id| self.images.get(&id)) else {
            return Ok(None);
        };
        let mut crop = [0; 4];
        let sides = [
            ("left", "right", "dimwidth"),
            ("top", "bottom", "dimheight"),
        ];
        for (i, (start, end, whole)) in sides.into_iter().enumerate() {
            let Some(whole) = number("imgDim", whole)?.filter(|v| *v > 0) else {
                continue;
            };
            let part = |v: u32| (u64::from(v.min(whole)) * 100_000 / u64::from(whole)) as u32;
            crop[i] = part(number("imgClip", start)?.unwrap_or(0));
            crop[i + 2] = 100_000 - part(number("imgClip", end)?.unwrap_or(whole));
        }
        Ok(Some(Image {
            id: pic.span.start,
            shape: None,
            width,
            height,
            crop,
            // shortcut: the file has no outline, trace the clear parts of the picture when a document with TIGHT shows it
            room: [0; 4],
            contour: Vec::new(),
            float,
            data: data.clone(),
        }))
    }

    /// A drawn shape.
    // shortcut: text in turned shapes stays upright and round corners are left out, draw them when they can be compared with Hangul
    fn shape(&mut self, e: &Element, frame: Frame) -> Result<Image, HwpxError> {
        let xml = self.xml;
        let (float, width, height) = frame;
        let matrix = self.matrix(e)?;
        // Matrices that only scale leave mirroring to `flip`.
        let [a, b, _, d, e5, _] = matrix;
        let is_turned = b.abs() > 0.001 || d.abs() > 0.001 || a < 0. || e5 < 0.;
        // Points are measured in the size the shape was drawn with.
        let part = |p: &Element, name: &str, side: &str| -> Result<i32, HwpxError> {
            let whole = number(xml, child(e, "orgSz"), side)?.unwrap_or(0).max(1);
            let v = p.attr(xml, name)?.and_then(|v| v.parse::<i32>().ok());
            let v = i64::from(v.unwrap_or(0)) * 21600 / i64::from(whole);
            let flip = if side == "width" {
                "horizontal"
            } else {
                "vertical"
            };
            let is_flipped = !is_turned && number(xml, child(e, "flip"), flip)? == Some(1);
            let v = if is_flipped { 21600 - v } else { v };
            Ok(v.clamp(-216_000, 216_000) as i32)
        };
        let kind = local(e);
        let mut outline = if kind == "ellipse" && is_turned {
            let at = |i: i32| {
                let (sin, cos) = (f64::from(i) * std::f64::consts::PI / 32.).sin_cos();
                let place = |v: f64| (10800. * (1. + v)).round() as i32;
                (place(cos), place(sin))
            };
            Outline::Corners {
                points: (0..64).map(at).collect(),
                is_closed: true,
            }
        } else if kind == "ellipse" {
            Outline::Ellipse
        } else if kind == "arc" {
            let mut ends = [(0, 0); 3];
            for (end, name) in ends.iter_mut().zip(["center", "ax1", "ax2"]) {
                if let Some(p) = child(e, name) {
                    *end = (part(p, "x", "width")?, part(p, "y", "height")?);
                }
            }
            let kind = e.attr(xml, "type")?;
            arc(ends, kind.as_deref())
        } else {
            let mut points = Vec::new();
            let mut straight = Vec::new();
            for p in &e.children {
                match local(p) {
                    "pt" | "pt0" | "pt1" | "pt2" | "pt3" | "startPt" | "endPt" => {
                        points.push((part(p, "x", "width")?, part(p, "y", "height")?));
                    }
                    "seg" => {
                        if points.is_empty() {
                            points.push((part(p, "x1", "width")?, part(p, "y1", "height")?));
                        }
                        points.push((part(p, "x2", "width")?, part(p, "y2", "height")?));
                        straight.push(p.attr(xml, "type")?.as_deref() == Some("LINE"));
                    }
                    _ => {}
                }
            }
            let is_closed = match kind {
                "line" | "connectLine" => false,
                // Hangul fills an open polygon, but draws no line from its end to its start.
                "curve" | "polygon" => points.len() > 2 && points.first() == points.last(),
                _ => true,
            };
            if kind == "curve" {
                points = curve(&points, &straight);
            }
            let ratio = number(xml, Some(e), "ratio")?.unwrap_or(0);
            if kind == "rect" && ratio > 0 {
                let size = child(e, "orgSz");
                let side = |name| number(xml, size, name).map(|v| f64::from(v.unwrap_or(0).max(1)));
                points = rounded(&points, (side("width")?, side("height")?), ratio);
            }
            Outline::Corners { points, is_closed }
        };
        // The box of the shape, for a picture that fills it.
        let mut corners = [(0, 0), (21600, 0), (0, 21600)];
        if is_turned && let Outline::Corners { points, .. } = &mut outline {
            let size = |name| -> Result<f64, HwpxError> {
                Ok(number(xml, child(e, "orgSz"), name)?
                    .unwrap_or(0)
                    .max(1)
                    .into())
            };
            let size = (size("width")?, size("height")?);
            let [left, top, width, height] = bounds(matrix, size);
            let [a, b, c, d, e, f] = matrix;
            for (x, y) in points.iter_mut().chain(&mut corners) {
                let from = (
                    f64::from(*x) / 21600. * size.0,
                    f64::from(*y) / 21600. * size.1,
                );
                let part = |v: f64, whole: f64| {
                    (v / whole.max(1.) * 21600.)
                        .round()
                        .clamp(-216_000., 216_000.) as i32
                };
                *x = part(a * from.0 + b * from.1 + c - left, width);
                *y = part(d * from.0 + e * from.1 + f - top, height);
            }
        }
        let shown = |e: Option<&Element>, name| -> Result<Option<u32>, HwpxError> {
            let value = e.map(|e| e.attr(xml, name)).transpose()?.flatten();
            Ok(value.and_then(|v| color(&v)))
        };
        let brush = child(e, "fillBrush");
        let mut fill = shown(brush.and_then(|b| child(b, "winBrush")), "faceColor")?;
        let mut gradient = None;
        if let Some(e) = brush.and_then(|b| child(b, "gradation")) {
            let mut colors = Vec::new();
            for color in &e.children {
                colors.extend(shown(Some(color), "value")?);
            }
            let ends = colors.first().copied().zip(colors.last().copied());
            // shortcut: other kinds are filled with the color between their ends, draw them when they can be compared with Hangul
            if e.attr(xml, "type")?.as_deref() == Some("LINEAR") && colors.len() > 1 {
                let center = |name| -> Result<u32, HwpxError> {
                    Ok(number(xml, Some(e), name)?.unwrap_or(50).min(100))
                };
                let angle = e.attr(xml, "angle")?.and_then(|v| v.parse::<i32>().ok());
                gradient = Some(Gradient {
                    colors,
                    angle: angle.unwrap_or(0) % 360,
                    center: (center("centerX")?, center("centerY")?),
                });
            }
            fill = ends.map(|(a, b)| {
                let [a, b] = [a, b].map(u32::to_be_bytes);
                u32::from_be_bytes(std::array::from_fn(|i| a[i].midpoint(b[i])))
            });
        }
        let brush = brush.and_then(|b| child(b, "imgBrush"));
        let mode = brush.map(|b| b.attr(xml, "mode")).transpose()?.flatten();
        // shortcut: pictures that are repeated or keep their size are left out, draw them when they can be compared with Hangul
        let brush = brush.filter(|_| mode.as_deref() == Some("TOTAL"));
        let id = brush.and_then(|b| child(b, "img"));
        let id = id.map(|i| i.attr(xml, "binaryItemIDRef")).transpose()?;
        let data = id.flatten().and_then(|id| self.images.get(&id));
        // shortcut: in the one sample Hangul draws it 5 pixels to the left and 4 below, find the rule when there are more
        let mut picture = data.map(|data| Filling {
            data: data.clone(),
            corners,
        });
        let is_open = matches!(
            outline,
            Outline::Corners {
                is_closed: false,
                ..
            }
        );
        if is_open && kind != "polygon" {
            (fill, gradient, picture) = (None, None, None);
        }
        let line = match child(e, "lineShape") {
            Some(line) if line.attr(xml, "style")?.as_deref() != Some("NONE") => Some(Border {
                width: number(xml, Some(line), "width")?.unwrap_or(0).min(7200),
                color: shown(Some(line), "color")?.unwrap_or(0),
            }),
            _ => None,
        };
        let style = child(e, "lineShape").map(|l| l.attr(xml, "style"));
        // Only `DOT` is measured in a picture by Hangul.
        // shortcut: the others follow their names and double lines are solid, measure them when a sample has some
        let dashes: &[u32] = match style.transpose()?.flatten().as_deref() {
            Some("DOT") => &[8, 4],
            Some("DASH") => &[12, 4],
            Some("LONG_DASH") => &[16, 4],
            Some("DASH_DOT") => &[12, 4, 1, 4],
            Some("DASH_DOT_DOT") => &[12, 4, 1, 4, 1, 4],
            _ => &[],
        };
        let tip = |style, fill| -> Result<Option<Tip>, HwpxError> {
            let line = child(e, "lineShape");
            let style = line.map(|l| l.attr(xml, style)).transpose()?.flatten();
            let style = style.unwrap_or_default();
            let kind = match style
                .trim_start_matches("EMPTY_")
                .trim_start_matches("FILLED_")
            {
                "ARROW" => TipKind::Arrow,
                "SPEAR" => TipKind::Spear,
                "CONCAVE_ARROW" => TipKind::ConcaveArrow,
                "DIAMOND" => TipKind::Diamond,
                "CIRCLE" => TipKind::Circle,
                "BOX" => TipKind::Box,
                _ => return Ok(None),
            };
            // Whether an `EMPTY_BOX` is empty is told by the other attribute.
            let is_filled = number(xml, line, fill)? == Some(1);
            Ok(Some(Tip { kind, is_filled }))
        };
        let tips = [tip("headStyle", "headfill")?, tip("tailStyle", "tailfill")?];
        let shadow = child(e, "shadow");
        let kind = shadow.map(|s| s.attr(xml, "type")).transpose()?.flatten();
        // shortcut: slanted and resized shadows are left out, draw them when a sample has some
        let side = match kind.as_deref() {
            Some("PARELLEL_LEFTTOP") => Some((-1, -1)),
            Some("PARELLEL_RIGHTTOP") => Some((1, -1)),
            Some("PARELLEL_LEFTBOTTOM") => Some((-1, 1)),
            Some("PARELLEL_RIGHTBOTTOM") => Some((1, 1)),
            _ => None,
        };
        let shadow = match (shadow, side) {
            (Some(s), Some((right, down))) => {
                let offset = |name| -> Result<i32, HwpxError> {
                    let v = s.attr(xml, name)?.and_then(|v| v.parse::<i32>().ok());
                    Ok(v.unwrap_or(0).clamp(-72_000, 72_000))
                };
                // Hangul's pictures show the offsets added to 2 mm.
                Some(Shadow {
                    x: right * 567 + offset("offsetX")?,
                    y: down * 567 + offset("offsetY")?,
                    color: shown(Some(s), "color")?.unwrap_or(0),
                    clear: number(xml, Some(s), "alpha")?.unwrap_or(0).min(255) as u8,
                })
            }
            _ => None,
        };
        let text = child(e, "drawText");
        let list = text.and_then(|t| child(t, "subList"));
        let align = list.map(|l| l.attr(xml, "vertAlign")).transpose()?;
        let align = match align.flatten().as_deref() {
            Some("CENTER") => CellAlign::Center,
            Some("BOTTOM") => CellAlign::Bottom,
            _ => CellAlign::Top,
        };
        let margin = text.and_then(|t| child(t, "textMargin"));
        let margin = |name| -> Result<u32, HwpxError> {
            Ok((number(xml, margin, name)?.unwrap_or(0) / TWIP).min(31680))
        };
        let margins = CellMargins {
            top: margin("top")?,
            right: margin("right")?,
            bottom: margin("bottom")?,
            left: margin("left")?,
        };
        // shortcut: page numbers in shapes show 1, count them when a document has some
        let text = list.map(|l| self.separate(l)).transpose()?;
        Ok(Image {
            id: e.span.start,
            width,
            height,
            crop: [0; 4],
            float,
            room: [0; 4],
            contour: Vec::new(),
            data: Arc::default(),
            shape: Some(Shape {
                outline,
                fill,
                gradient,
                picture,
                line,
                dashes: dashes.to_vec(),
                tips,
                shadow,
                text: text.map(Arc::new),
                align,
                margins,
                parts: Vec::new(),
                equation: None,
            }),
        })
    }

    fn run(
        &mut self,
        run: &Element,
        out: &mut Vec<Inline>,
        tables: &mut Vec<Arc<Block>>,
    ) -> Result<(), HwpxError> {
        let start = run.span.start;
        let id = run.attr(self.xml, "charPrIDRef")?;
        let id = id.unwrap_or_else(|| "0".into());
        if let Some(format) = self.header.chars.get(&id) {
            self.styles.runs.insert(start, format.clone());
        }
        self.sources.chars.insert(start, id);
        let format = RunFormat {
            source: Some(start..run.content.start),
            changes: CharFormat::default(),
        };
        let before = out.len();
        let mut children = run.children.iter().peekable();
        while let Some(child) = children.next() {
            let mut source = child.span.clone();
            let kind = match local(child) {
                "t" => {
                    self.text(child, start, &format, out)?;
                    continue;
                }
                "secPr" => {
                    // Headers and footers go on until others are set.
                    self.page = Section {
                        headers: self.page.headers,
                        footers: self.page.footers,
                        page_numbers: self.page.page_numbers,
                        ..page(self.xml, child)?
                    };
                    let shown = self::child(child, "visibility");
                    for (i, name) in ["hideFirstHeader", "hideFirstFooter", "hideFirstPageNum"]
                        .iter()
                        .enumerate()
                    {
                        self.page.hides_first[i] = number(self.xml, shown, name)? == Some(1);
                    }
                    let outline = child.attr(self.xml, "outlineShapeIDRef")?;
                    self.outline = outline.unwrap_or_default();
                    // `tabStop` is for older readers and twice as long.
                    // shortcut: the last section decides for all, keep it by section when a document has different ones
                    let distance = match number(self.xml, Some(child), "tabStopVal")? {
                        Some(v) => Some(v),
                        None => number(self.xml, Some(child), "tabStop")?.map(|v| v / 2),
                    };
                    self.styles.default_tab = distance.map(|v| (v / 5).min(31680));
                    // The columns belong to the page setup.
                    let columns = children.next_if(|next| {
                        local(next) == "ctrl"
                            && next.children.first().is_some_and(|c| local(c) == "colPr")
                    });
                    source.end = columns.map_or(source.end, |c| c.span.end);
                    self.setup = Some(source.clone());
                    OpaqueKind::Hidden
                }
                "tbl" => {
                    tables.push(Arc::new(Block::Table(self.table(child)?)));
                    OpaqueKind::Hidden
                }
                "ctrl" => match child.children.first().map_or("", local) {
                    "fieldBegin" => OpaqueKind::Open,
                    "fieldEnd" => OpaqueKind::Close,
                    "header" => {
                        self.running(&child.children[0], 0)?;
                        OpaqueKind::Hidden
                    }
                    "footer" => {
                        self.running(&child.children[0], 1)?;
                        OpaqueKind::Hidden
                    }
                    "autoNum" => match self.field(&child.children[0])? {
                        // In text it is one character that can be deleted but not edited.
                        Some(field) if !self.is_running => {
                            self.styles.fields.insert(source.start, field);
                            // Gives the number the format of its run.
                            out.push(Inline::Text {
                                text: String::new(),
                                format: format.clone(),
                            });
                            OpaqueKind::Object
                        }
                        Some(field) => {
                            self.styles.fields.insert(source.start, field);
                            out.push(Inline::Opaque {
                                source: source.clone(),
                                kind: OpaqueKind::Open,
                            });
                            // Gives the number the format of its run.
                            out.push(Inline::Text {
                                text: "1".into(),
                                format: format.clone(),
                            });
                            OpaqueKind::Close
                        }
                        None => OpaqueKind::Object,
                    },
                    "pageNum" => {
                        self.page_number(&child.children[0])?;
                        OpaqueKind::Hidden
                    }
                    "pageHiding" => {
                        for (i, name) in ["hideHeader", "hideFooter", "hidePageNum"]
                            .iter()
                            .enumerate()
                        {
                            let hides = number(self.xml, child.children.first(), name)?;
                            self.change.hides[i] |= hides == Some(1);
                        }
                        OpaqueKind::Hidden
                    }
                    "newNum" => {
                        let new = &child.children[0];
                        if new.attr(self.xml, "numType")?.as_deref() == Some("PAGE") {
                            self.change.number = number(self.xml, Some(new), "num")?;
                        }
                        OpaqueKind::Hidden
                    }
                    "footNote" | "endNote" => OpaqueKind::Object,
                    _ => OpaqueKind::Hidden,
                },
                _ => {
                    // Charts have an object with their picture for older readers.
                    let older = self::child(child, "default").and_then(|d| d.children.first());
                    let object = older.unwrap_or(child);
                    if let Some(frame) = self.frame(object)?
                        && let Some(mut image) = self.object(object, frame)?
                    {
                        let margins = child_margins(self.xml, object)?;
                        make_room(&mut image, margins);
                        self.styles.images.insert(source.start, Arc::new(image));
                    }
                    OpaqueKind::Object
                }
            };
            self.sources.owners.insert(source.start, (start, false));
            out.push(Inline::Opaque { source, kind });
        }
        // Remembers the format for text that is typed there.
        if !out[before..]
            .iter()
            .any(|i| matches!(i, Inline::Text { .. }))
        {
            out.push(Inline::Text {
                text: String::new(),
                format,
            });
        }
        Ok(())
    }

    fn text(
        &mut self,
        t: &Element,
        run: usize,
        format: &RunFormat,
        out: &mut Vec<Inline>,
    ) -> Result<(), HwpxError> {
        let xml = self.xml;
        let plain = |range: Range<usize>| -> Result<String, HwpxError> {
            let piece = Element {
                name: t.name,
                span: range.clone(),
                content: range,
                children: Vec::new(),
            };
            // Tabs and line breaks are elements; as characters they are only white space.
            Ok(piece.text(xml)?.replace(['\t', '\n', '\r'], " "))
        };
        let mut text = String::new();
        let mut at = t.content.start;
        for (i, child) in t.children.iter().enumerate() {
            // Inside of deleted text.
            if child.span.start < at {
                continue;
            }
            text.push_str(&plain(at..child.span.start)?);
            at = child.span.end;
            match local(child) {
                "tab" => {
                    let tabs = self.sources.tabs.entry(run).or_default();
                    tabs.push(child.span.clone());
                    text.push('\t');
                }
                "lineBreak" => text.push('\n'),
                "nbSpace" => text.push('\u{A0}'),
                "fwSpace" => text.push('\u{2002}'),
                "hyphen" => text.push('\u{2011}'),
                name => {
                    // shortcut: deleted text that goes on in another run is shown, hide it when tracked changes are read
                    if name == "deleteBegin" {
                        let end = t.children[i..].iter().find(|c| local(c) == "deleteEnd");
                        at = end.map_or(at, |e| e.span.end);
                    }
                    if !text.is_empty() {
                        out.push(Inline::Text {
                            text: std::mem::take(&mut text),
                            format: format.clone(),
                        });
                    }
                    let source = child.span.start..at;
                    self.sources.owners.insert(source.start, (run, true));
                    out.push(Inline::Opaque {
                        source,
                        kind: OpaqueKind::Hidden,
                    });
                }
            }
        }
        text.push_str(&plain(at..t.content.end)?);
        if !text.is_empty() {
            out.push(Inline::Text {
                text,
                format: format.clone(),
            });
        }
        Ok(())
    }

    fn table(&mut self, e: &Element) -> Result<Table, HwpxError> {
        let id = self.id();
        let xml = self.xml;
        let rows: Vec<_> = e.children.iter().filter(|c| local(c) == "tr").collect();
        let repeats = e.attr(xml, "repeatHeader")?.as_deref() == Some("1");
        let splits = e.attr(xml, "pageBreak")?.as_deref() == Some("CELL");
        // Cells by row and column, also where a merged cell goes on.
        let mut grid: Vec<BTreeMap<usize, Cell>> = vec![BTreeMap::new(); rows.len()];
        let mut headers = vec![repeats; rows.len()];
        let margins = |e| -> Result<CellMargins, HwpxError> {
            // Sides that are not set hold the largest number.
            let side = |name| -> Result<u32, HwpxError> {
                let twips = number(xml, e, name)?.unwrap_or(0) / TWIP;
                Ok(if twips > 31680 { 0 } else { twips })
            };
            Ok(CellMargins {
                top: side("top")?,
                right: side("right")?,
                bottom: side("bottom")?,
                left: side("left")?,
            })
        };
        let inner = margins(child(e, "inMargin"))?;
        let mut widths = Vec::new();
        let mut heights = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            for cell in row.children.iter().filter(|c| local(c) == "tc") {
                let next = grid[r].last_key_value().map_or(0, |(at, c)| at + c.span);
                let at = number(xml, child(cell, "cellAddr"), "colAddr")?;
                let at = at.map_or(next, |c| c as usize).min(MAX_COLUMNS);
                let spans = child(cell, "cellSpan");
                let span = number(xml, spans, "colSpan")?.unwrap_or(1) as usize;
                let span = span.clamp(1, MAX_COLUMNS);
                let height = number(xml, spans, "rowSpan")?.unwrap_or(1) as usize;
                let height = height.clamp(1, rows.len() - r);
                let size = child(cell, "cellSz");
                widths.push((at, span, number(xml, size, "width")?.unwrap_or(0)));
                heights.push((r, height, number(xml, size, "height")?.unwrap_or(0)));
                let margins = match cell.attr(xml, "hasMargin")?.as_deref() {
                    Some("1") => margins(child(cell, "cellMargin"))?,
                    _ => inner,
                };
                let align = child(cell, "subList").map(|l| l.attr(xml, "vertAlign"));
                let align = match align.transpose()?.flatten().as_deref() {
                    Some("CENTER") => CellAlign::Center,
                    Some("BOTTOM") => CellAlign::Bottom,
                    _ => CellAlign::Top,
                };
                let look = cell.attr(xml, "borderFillIDRef")?;
                let look = look.and_then(|id| self.header.fills.get(&id).copied());
                let (borders, fill) = look.unwrap_or_default();
                headers[r] &= cell.attr(xml, "header")?.as_deref() == Some("1");
                let mut blocks = Vec::new();
                for list in cell.children.iter().filter(|c| local(c) == "subList") {
                    for p in list.children.iter().filter(|c| local(c) == "p") {
                        blocks.extend(self.paragraph(p, list.content.start, false)?);
                    }
                }
                let below = Cell {
                    blocks: Vec::new(),
                    span,
                    continues: true,
                    align,
                    margins,
                    borders,
                    fill,
                };
                for row in grid.iter_mut().skip(r + 1).take(height - 1) {
                    row.entry(at).or_insert_with(|| below.clone());
                }
                let cell = Cell {
                    blocks,
                    span,
                    continues: false,
                    align,
                    margins,
                    borders,
                    fill,
                };
                if grid[r].insert(at, cell).is_some_and(|c| !c.continues) {
                    return Err(HwpxError::Malformed("two table cells are in one place"));
                }
            }
        }
        let mut heights = tracks(heights);
        heights.resize(grid.len(), 0);
        let rows = grid.into_iter().zip(headers).zip(heights);
        let rows = rows.map(|((row, is_header), height)| {
            let mut cells = Vec::new();
            let mut end = 0;
            for (at, cell) in row {
                if at > end {
                    cells.push(Cell {
                        blocks: Vec::new(),
                        span: at - end,
                        continues: false,
                        align: CellAlign::Top,
                        margins: inner,
                        borders: Default::default(),
                        fill: None,
                    });
                }
                end = end.max(at) + cell.span;
                cells.push(cell);
            }
            Row {
                is_header: is_header && !cells.is_empty(),
                keep_whole: !splits,
                height,
                cells,
            }
        });
        Ok(Table {
            id,
            columns: tracks(widths),
            rows: rows.collect(),
        })
    }
}

/// Sizes of rows or columns in twips from the place, span and size of each cell, 0 when unknown.
fn tracks(mut cells: Vec<(usize, usize, u32)>) -> Vec<u32> {
    let count = cells.iter().map(|(at, span, _)| at + span).max();
    let mut out = vec![0u32; count.unwrap_or(0)];
    cells.sort_by_key(|(_, span, _)| *span);
    for (at, span, size) in cells {
        let covered = &mut out[at..at + span];
        if span == 1 {
            covered[0] = covered[0].max(size);
            continue;
        }
        // Merged cells tell only what the others leave open.
        let known = covered.iter().fold(0u32, |a, v| a.saturating_add(*v));
        let open = covered.iter().filter(|v| **v == 0).count() as u32;
        for v in covered.iter_mut().filter(|v| **v == 0) {
            *v = size.saturating_sub(known) / open;
        }
    }
    out.into_iter().map(|v| (v / TWIP).min(31680)).collect()
}

fn page(xml: &str, e: &Element) -> Result<Section, HwpxError> {
    let Some(page) = child(e, "pagePr") else {
        return Ok(Section::default());
    };
    let margin = child(page, "margin");
    let twips = |e, name| -> Result<u32, HwpxError> {
        Ok((number(xml, e, name)?.unwrap_or(0) / TWIP).min(31680))
    };
    let mut width = twips(Some(page), "width")?;
    let mut height = twips(Some(page), "height")?;
    if width == 0 || height == 0 {
        return Err(HwpxError::Malformed("a page has no size"));
    }
    // The size is that of the paper before it is turned.
    if page.attr(xml, "landscape")?.as_deref() == Some("NARROWLY") {
        std::mem::swap(&mut width, &mut height);
    }
    let first_number = number(xml, child(e, "startNum"), "page")?;
    Ok(Section {
        width,
        height,
        header: twips(margin, "top")?,
        footer: twips(margin, "bottom")?,
        overlaps: [true; 2],
        // Zero goes on counting.
        first_number: first_number.filter(|n| *n > 0),
        // Text starts below the header, which has its own room.
        top: twips(margin, "top")? + twips(margin, "header")?,
        right: twips(margin, "right")?,
        bottom: twips(margin, "bottom")? + twips(margin, "footer")?,
        left: twips(margin, "left")? + twips(margin, "gutter")?,
        ..Section::default()
    })
}

struct Writer<'a> {
    file: &'a Hwpx,
    /// Paragraphs by the start of their source.
    original: BTreeMap<usize, &'a Paragraph>,
    current: BTreeMap<usize, Vec<&'a Paragraph>>,
    formats: Formats<'a>,
    /// How many tabs of a run were written.
    tabs: BTreeMap<usize, usize>,
}

impl Writer<'_> {
    /// Copies a part of the source with the changed paragraphs in it, also those in tables. The
    /// first paragraph gets the page `setup`.
    fn copy(
        &mut self,
        range: Range<usize>,
        mut setup: Option<Range<usize>>,
        out: &mut String,
    ) -> Result<(), HwpxError> {
        let xml = &self.file.xml;
        let inside: Vec<_> = self
            .original
            .range(range.clone())
            .map(|(_, p)| *p)
            .collect();
        let mut copied = range.start;
        for original in inside {
            // Was written with the paragraph around it.
            if original.source.start < copied {
                continue;
            }
            // None are left when it was merged, several when it was split.
            let now = self.current.remove(&original.source.start);
            let now = now.unwrap_or_default();
            if now == [original] {
                setup = None;
                continue;
            }
            out.push_str(&xml[copied..original.source.start]);
            for (i, p) in now.into_iter().enumerate() {
                self.paragraph(p, i > 0, setup.take(), out)?;
            }
            copied = original.source.end;
        }
        out.push_str(&xml[copied..range.end]);
        Ok(())
    }

    fn paragraph(
        &mut self,
        p: &Paragraph,
        is_copy: bool,
        setup: Option<Range<usize>>,
        out: &mut String,
    ) -> Result<(), HwpxError> {
        let file = self.file;
        let source = &file.xml[p.source.clone()];
        // The fragment was well formed when the document was read.
        let element = xml::parse(source)?;
        let hp = split(element.name).0;
        let mut tag = opening(source, &element);
        if p.format != ParagraphFormat::default() {
            let from = element.attr(source, "paraPrIDRef")?.unwrap_or_default();
            let id = self.formats.paragraph(&from, p.format.clone())?;
            tag = with_attribute(&tag, "paraPrIDRef", &id);
        }
        if is_copy {
            for name in ["pageBreak", "columnBreak"] {
                tag = with_attribute(&tag, name, "0");
            }
        }
        out.push_str(&tag);

        let style = p.style.as_ref().and_then(|s| file.header.styles.get(s));
        let style = style.map_or("0", |id| id);
        let char = |run: usize| file.sources.chars.get(&run).map_or("0", |id| id);
        let mut has_run = false;
        if let Some(setup) = setup {
            let (run, _) = file.sources.owners[&setup.start];
            let content = &file.xml[setup];
            let id = char(run);
            out.push_str(&format!(
                r#"<{hp}run charPrIDRef="{id}">{content}</{hp}run>"#
            ));
            has_run = true;
        }
        let mut empty = None;
        for inline in &p.inlines {
            match inline {
                Inline::Text { text, format } => {
                    let run = format.source.as_ref().map(|s| s.start);
                    let mut id = run.map_or(style, char).to_owned();
                    if format.changes != CharFormat::default() {
                        id = self.formats.char(&id, &format.changes)?;
                    }
                    if text.is_empty() {
                        empty.get_or_insert(id);
                        continue;
                    }
                    out.push_str(&format!(r#"<{hp}run charPrIDRef="{id}"><{hp}t>"#));
                    self.text(hp, run, text, out)?;
                    out.push_str(&format!("</{hp}t></{hp}run>"));
                    has_run = true;
                }
                Inline::Opaque { source, .. } => {
                    if file
                        .sections
                        .iter()
                        .any(|s| s.setup.as_ref() == Some(source))
                    {
                        continue;
                    }
                    let Some((run, in_text)) = file.sources.owners.get(&source.start) else {
                        out.push_str(&file.xml[source.clone()]);
                        continue;
                    };
                    let (open, close) = match in_text {
                        true => (format!("<{hp}t>"), format!("</{hp}t>")),
                        false => Default::default(),
                    };
                    out.push_str(&format!(r#"<{hp}run charPrIDRef="{}">{open}"#, char(*run)));
                    self.copy(source.clone(), None, out)?;
                    out.push_str(&format!("{close}</{hp}run>"));
                    has_run = true;
                }
            }
        }
        if !has_run {
            let id = empty.as_deref().unwrap_or(style);
            out.push_str(&format!(r#"<{hp}run charPrIDRef="{id}"/>"#));
        }
        out.push_str(&format!("</{}>", element.name));
        Ok(())
    }

    fn text(
        &mut self,
        hp: &str,
        run: Option<usize>,
        text: &str,
        out: &mut String,
    ) -> Result<(), HwpxError> {
        const SPECIAL: [char; 5] = ['\t', '\n', '\u{A0}', '\u{2002}', '\u{2011}'];
        for piece in text.split_inclusive(SPECIAL) {
            let plain = piece.strip_suffix(SPECIAL).unwrap_or(piece);
            let invalid = |c: &char| matches!(c, '\0'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}');
            if let Some(c) = plain.chars().find(invalid) {
                return Err(HwpxError::InvalidCharacter(c as u32));
            }
            out.push_str(&partial_escape(plain));
            let name = match piece[plain.len()..].chars().next() {
                Some('\t') => {
                    // Keeps the width and leader of tabs.
                    // shortcut: they move to the next tab of the run when one is deleted, keep them in the model when tabs can be edited
                    let used = run.map(|run| self.tabs.entry(run).or_default());
                    let tabs = run.and_then(|run| self.file.sources.tabs.get(&run));
                    if let (Some(used), Some(tabs)) = (used, tabs)
                        && let Some(tab) = tabs.get(*used)
                    {
                        *used += 1;
                        out.push_str(&self.file.xml[tab.clone()]);
                        continue;
                    }
                    "tab"
                }
                Some('\n') => "lineBreak",
                Some('\u{A0}') => "nbSpace",
                Some('\u{2002}') => "fwSpace",
                Some(_) => "hyphen",
                None => continue,
            };
            out.push_str(&format!("<{hp}{name}/>"));
        }
        Ok(())
    }
}

/// The `outMargin` of an object in twips: top, right, bottom and left.
fn child_margins(xml: &str, e: &Element) -> Result<[u32; 4], HwpxError> {
    let mut margins = [0; 4];
    for (side, name) in margins.iter_mut().zip(["top", "right", "bottom", "left"]) {
        let v = number(xml, child(e, "outMargin"), name)?.unwrap_or(0) / TWIP;
        // Sides that are not set hold the largest number.
        *side = if v > 31680 { 0 } else { v };
    }
    Ok(margins)
}

/// Makes room for the shadow of a shape as Hangul does: a floating shape moves so that its shadow
/// starts at its place, and in the text both are as large as one character.
// shortcut: the room text keeps free around floating shapes leaves the shadow out, add it when a document shows it
fn make_room(image: &mut Image, margins: [u32; 4]) {
    let shadow = image.shape.as_ref().and_then(|s| s.shadow);
    let (x, y) = shadow.map_or((0, 0), |s| (s.x, s.y));
    let [above, right, below, left] = [-y, x, y, -x].map(|v| v.max(0) as u32 / TWIP);
    let Some(float) = &mut image.float else {
        let [a, b, c, d] = margins;
        image.room = [a + above, b + right, c + below, d + left];
        return;
    };
    for (spot, by) in [(&mut float.x.1, left), (&mut float.y.1, above)] {
        if let Spot::Offset(v) = spot {
            *v = v.saturating_add(by as i32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{Gap, LineSpacing, Op};
    use std::io::{Cursor, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    const HEADER: &str = r##"<hh:head xmlns:hh="h" xmlns:hc="c" xmlns:hp="p"><hh:refList><hh:fontfaces itemCnt="4"><hh:fontface lang="HANGUL" fontCnt="1"><hh:font id="0" face="바탕" type="TTF" isEmbedded="0"/></hh:fontface><hh:fontface lang="LATIN" fontCnt="1"><hh:font id="0" face="Arial" type="TTF" isEmbedded="0"/></hh:fontface><hh:fontface lang="HANJA" fontCnt="1"><hh:font id="0" face="바탕" type="TTF" isEmbedded="0"/></hh:fontface><hh:fontface lang="JAPANESE" fontCnt="1"><hh:font id="0" face="바탕" type="TTF" isEmbedded="0"/></hh:fontface></hh:fontfaces><hh:charProperties itemCnt="1"><hh:charPr id="0" height="1000" textColor="#000000"><hh:fontRef hangul="0" latin="0"/><hh:underline type="NONE" shape="SOLID" color="#000000"/><hh:strikeout shape="3D" color="#000000"/></hh:charPr></hh:charProperties><hh:paraProperties itemCnt="1"><hh:paraPr id="0"><hh:align horizontal="JUSTIFY" vertical="BASELINE"/><hp:switch><hp:case hp:required-namespace="x"><hh:margin><hc:intent value="-1000" unit="HWPUNIT"/><hc:left value="500" unit="HWPUNIT"/><hc:right value="0" unit="HWPUNIT"/><hc:prev value="0" unit="HWPUNIT"/><hc:next value="0" unit="HWPUNIT"/></hh:margin><hh:lineSpacing type="PERCENT" value="160" unit="HWPUNIT"/></hp:case><hp:default><hh:margin><hc:intent value="-2000" unit="HWPUNIT"/><hc:left value="1000" unit="HWPUNIT"/><hc:right value="0" unit="HWPUNIT"/><hc:prev value="0" unit="HWPUNIT"/><hc:next value="0" unit="HWPUNIT"/></hh:margin><hh:lineSpacing type="PERCENT" value="160" unit="HWPUNIT"/></hp:default></hp:switch></hh:paraPr></hh:paraProperties><hh:styles itemCnt="1"><hh:style id="0" charPrIDRef="0" paraPrIDRef="0"/></hh:styles></hh:refList></hh:head>"##;
    const SETUP: &str = r#"<hp:secPr><hp:pagePr landscape="WIDELY" width="59528" height="84188"><hp:margin header="1000" footer="1000" gutter="0" left="8504" right="8504" top="5668" bottom="4252"/></hp:pagePr></hp:secPr><hp:ctrl><hp:colPr/></hp:ctrl>"#;

    fn file(sections: &[&str], manifest: &str) -> Vec<u8> {
        file_with(HEADER, sections, manifest)
    }

    fn file_with(header: &str, sections: &[&str], manifest: &str) -> Vec<u8> {
        let mut items = String::new();
        let mut spine = String::new();
        let mut parts = vec![
            ("mimetype".to_owned(), "application/hwp+zip".to_owned()),
            ("META-INF/manifest.xml".into(), manifest.into()),
            ("META-INF/container.xml".into(), r#"<c><rootfiles><rootfile full-path="Contents/content.hpf" media-type="application/hwpml-package+xml"/></rootfiles></c>"#.into()),
            ("Contents/header.xml".into(), header.into()),
            (PREVIEW.into(), "old".into()),
            ("BinData/a.png".into(), "data".into()),
        ];
        for (i, body) in sections.iter().enumerate() {
            let name = format!("Contents/section{i}.xml");
            items.push_str(&format!(r#"<i id="s{i}" href="{name}"/>"#));
            spine.push_str(&format!(r#"<r idref="s{i}"/>"#));
            parts.push((
                name,
                format!(r#"<hs:sec xmlns:hs="s" xmlns:hp="p">{body}</hs:sec>"#),
            ));
        }
        parts.push(("Contents/content.hpf".into(), format!(
            r#"<p><manifest><i id="h" href="Contents/header.xml"/><i id="a" href="BinData/a.png"/>{items}</manifest><spine>{spine}</spine></p>"#
        )));
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in parts {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn p(content: &str) -> String {
        format!(
            r#"<hp:p id="1" paraPrIDRef="0" styleIDRef="0" pageBreak="0"><hp:run charPrIDRef="0">{content}</hp:run></hp:p>"#
        )
    }

    #[test]
    fn reads_the_distance_of_default_tabs() {
        let distance = |attributes: &str| {
            let setup = SETUP.replace("<hp:secPr>", &format!("<hp:secPr {attributes}>"));
            let file = Hwpx::open(file(&[&p(&setup)], "")).unwrap();
            file.document().styles.default_tab
        };
        assert_eq!(distance(r#"tabStop="8000" tabStopVal="4000""#), Some(800));
        assert_eq!(distance(r#"tabStop="8000""#), Some(800));
        assert_eq!(distance(""), None);
    }

    fn texts(d: &Document) -> Vec<String> {
        d.paragraphs().iter().map(|p| p.text()).collect()
    }

    #[test]
    fn reads_headers_and_footers() {
        let running = |name: &str, pages: &str, content: &str| {
            let text = p(content);
            format!(
                r#"<hp:ctrl><hp:{name} id="1" applyPageType="{pages}"><hp:subList>{text}</hp:subList></hp:{name}></hp:ctrl>"#
            )
        };
        let number = |kind: &str| {
            format!(
                r#"<hp:ctrl><hp:autoNum num="1" numType="{kind}"><hp:autoNumFormat type="ROMAN_SMALL"/></hp:autoNum></hp:ctrl>"#
            )
        };
        let setup = SETUP.replace(
            "</hp:secPr>",
            r#"<hp:startNum page="3"/><hp:visibility hideFirstHeader="1" hideFirstFooter="0"/></hp:secPr>"#,
        );
        let numbers = format!("{}<hp:t>/</hp:t>{}", number("PAGE"), number("TOTAL_PAGE"));
        let first = [
            setup.as_str(),
            &running("header", "EVEN", "<hp:t>짝</hp:t>"),
            &running("header", "ODD", "<hp:t>홀</hp:t>")
                .replace("<hp:subList>", r#"<hp:subList vertAlign="CENTER">"#),
            &running("footer", "BOTH", &numbers),
            "<hp:t>x</hp:t>",
        ];
        let second = p(&format!("{SETUP}<hp:t>y</hp:t>"));
        let file = Hwpx::open(file(&[&p(&first.concat()), &second], "")).unwrap();
        let mut d = file.document().clone();
        assert_eq!(texts(&d), ["x", "y"]);

        let shown = |place: Option<usize>| {
            let document = &d.styles.running[place?];
            Some(texts(&document.with_fields((4, Default::default()), 9)).concat())
        };
        let all = |r: model::Running| [r.first, r.even, r.odd].map(shown);
        let some = |text: &str| Some(text.to_owned());
        let section = d.styles.sections.values().next().unwrap();
        assert_eq!(all(section.headers), [None, some("짝"), some("홀")]);
        assert_eq!(all(section.footers), [None, some("iv/9"), some("iv/9")]);
        assert_eq!(section.hides_first, [true, false, false]);
        assert_eq!(section.first_number, Some(3));
        let aligns: Vec<_> = d.styles.running_aligns.iter().collect();
        assert_eq!(aligns, [(&1, &CellAlign::Center)]);
        assert_eq!((section.header, section.footer), (1133, 850));
        // The next section goes on with them.
        let last = d.styles.last_section;
        assert_eq!(all(last.headers), [None, some("짝"), some("홀")]);
        assert_eq!((last.hides_first, last.first_number), ([false; 3], None));

        let node = d.paragraphs()[0].id;
        d.apply(Op::ReplaceText {
            node,
            range: 0..1,
            text: "새".into(),
        })
        .unwrap();
        let saved = Hwpx::open(file.save(&d).unwrap()).unwrap();
        assert_eq!(texts(saved.document()), ["새", "y"]);
        for part in &first[1..4] {
            assert!(saved.xml.contains(part));
        }
    }

    #[test]
    fn page_numbers_in_text_are_kept() {
        let number = r#"<hp:ctrl><hp:autoNum num="1" numType="PAGE"><hp:autoNumFormat type="DIGIT"/></hp:autoNum></hp:ctrl>"#;
        let body = p(&format!("{SETUP}<hp:t>a</hp:t>{number}<hp:t>b</hp:t>"));
        let file = Hwpx::open(file(&[&body], "")).unwrap();
        let mut d = file.document().clone();
        assert_eq!(texts(&d), ["a\u{FFFC}b"]);
        let fields: Vec<_> = d.styles.fields.values().copied().collect();
        assert_eq!(fields, [Field::Page(Some(Default::default()))]);
        let node = d.paragraphs()[0].id;
        d.apply(Op::ReplaceText {
            node,
            range: 0..1,
            text: "새".into(),
        })
        .unwrap();
        let saved = Hwpx::open(file.save(&d).unwrap()).unwrap();
        assert_eq!(texts(saved.document()), ["새\u{FFFC}b"]);
        assert!(saved.xml.contains(number));
    }

    #[test]
    fn headers_change_from_their_page_on() {
        let header = |text: &str| {
            let text = p(&format!("<hp:t>{text}</hp:t>"));
            format!(
                r#"<hp:ctrl><hp:header applyPageType="BOTH"><hp:subList>{text}</hp:subList></hp:header></hp:ctrl>"#
            )
        };
        let number = r#"<hp:ctrl><hp:pageNum pos="BOTTOM_CENTER" formatType="DIGIT"/></hp:ctrl>"#;
        let first = [
            p(&format!("{SETUP}{}<hp:t>a</hp:t>", header("A"))),
            p(&format!("{}{number}<hp:t>b</hp:t>", header("B"))),
            // The last paragraph of a section cannot be merged.
            p("<hp:t>e</hp:t>"),
        ];
        let second = p(&format!("{SETUP}<hp:t>c</hp:t>"));
        let file = Hwpx::open(file(&[&first.concat(), &second], "")).unwrap();
        let d = file.document();
        let look = |s: &Section| {
            let header = s.headers.odd.map(|place| texts(&d.styles.running[place]));
            (header.unwrap().concat(), s.page_numbers[1].odd.is_some())
        };
        let section = d.styles.sections.values().next().unwrap();
        assert_eq!(look(section), ("A".into(), false));
        let change = d.styles.page_changes[&d.paragraphs()[1].id];
        assert_eq!(look(&change.section.unwrap()), ("B".into(), true));
        // The next section goes on with the last ones.
        assert_eq!(look(&d.styles.last_section), ("B".into(), true));

        // The change is still found after its paragraph was merged into the one before.
        let mut d = d.clone();
        let (node, next) = (d.paragraphs()[0].id, d.paragraphs()[1].id);
        d.apply(Op::MergeParagraphs { node, next }).unwrap();
        let marks = d.paragraphs()[0].inlines.iter().filter_map(|i| match i {
            Inline::Opaque { source, .. } => d.styles.page_marks.get(&source.start),
            Inline::Text { .. } => None,
        });
        assert_eq!(marks.copied().collect::<Vec<_>>(), [node, next]);
    }

    #[test]
    fn reads_page_numbers() {
        let number = r#"<hp:ctrl><hp:pageNum pos="OUTSIDE_BOTTOM" formatType="ROMAN_SMALL" sideChar="-"/></hp:ctrl>"#;
        let first = p(&format!("{SETUP}{number}<hp:t>x</hp:t>"));
        let off = r#"<hp:ctrl><hp:pageNum pos="NONE"/></hp:ctrl>"#;
        let last = p(&format!("{SETUP}{off}<hp:t>z</hp:t>"));
        let second = p(&format!("{SETUP}<hp:t>y</hp:t>"));
        let file = Hwpx::open(file(&[&first, &second, &last], "")).unwrap();
        let styles = &file.document().styles;
        let shown = |place: Option<usize>| {
            let d = &styles.running[place?];
            let align = d.styles.layout(d.paragraphs()[0]).align;
            Some((
                texts(&d.with_fields((4, Default::default()), 9)).concat(),
                align.unwrap(),
            ))
        };
        // The second section goes on with them, the last one turns them off.
        assert_eq!(styles.sections.len(), 2);
        for section in styles.sections.values() {
            let [top, bottom] = section.page_numbers;
            assert_eq!(top, Running::default());
            assert_eq!(shown(bottom.even), Some(("- iv -".into(), Align::Left)));
            assert_eq!(shown(bottom.odd), Some(("- iv -".into(), Align::Right)));
        }
        assert_eq!(styles.last_section.page_numbers, [Running::default(); 2]);
    }

    #[test]
    fn reads_what_changes_pages() {
        let hiding =
            r#"<hp:ctrl><hp:pageHiding hideHeader="1" hideFooter="0" hidePageNum="1"/></hp:ctrl>"#;
        let new =
            |kind: &str| format!(r#"<hp:ctrl><hp:newNum num="7" numType="{kind}"/></hp:ctrl>"#);
        let cell = p(&format!("{}<hp:t>c</hp:t>", new("PAGE")));
        let table = format!(
            "<hp:tbl><hp:tr><hp:tc><hp:subList>{cell}</hp:subList></hp:tc></hp:tr></hp:tbl>"
        );
        let body = [
            p(&format!("{}{}<hp:t>a</hp:t>", new("PAGE"), new("PICTURE"))),
            p(&format!("{hiding}{table}")),
        ];
        let file = Hwpx::open(file(&[&body.concat()], "")).unwrap();
        let d = file.document();
        let Block::Table(table) = &*d.blocks[1] else {
            panic!("no table");
        };
        let change = |hides, number| PageChange {
            hides,
            number,
            section: None,
        };
        let changes = &d.styles.page_changes;
        let first = d.paragraphs()[0].id;
        assert_eq!(changes[&first], change([false; 3], Some(7)));
        assert_eq!(changes[&table.id], change([true, false, true], None));
    }

    #[test]
    fn reads_images_in_the_text() {
        let pic = |inline: u8, id: &str| {
            format!(
                r#"<hp:pic><hp:imgClip left="250" right="1000" top="0" bottom="400"/><hp:imgDim dimwidth="1000" dimheight="500"/><hc:img binaryItemIDRef="{id}"/><hp:sz width="5000" height="2500"/><hp:pos treatAsChar="{inline}"/></hp:pic>"#
            )
        };
        let body = p(&[pic(1, "a"), pic(0, "a"), pic(1, "missing")].concat());
        let file = Hwpx::open(file(&[&body], "")).unwrap();
        let images: Vec<_> = file.document().styles.images.values().collect();
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].width, images[0].height), (1000, 500));
        assert_eq!(images[0].crop, [25_000, 0, 0, 20_000]);
        assert_eq!(&*images[0].data, b"data");
        assert_eq!(texts(file.document()), [OBJECT.to_string().repeat(3)]);
    }

    #[test]
    fn reads_shapes_and_keeps_their_text() {
        let inner = p("<hp:t>안</hp:t>");
        let pos = r#"<hp:sz width="5000" height="2500"/><hp:pos treatAsChar="1"/>"#;
        let rect = format!(
            r##"<hp:rect><hp:orgSz width="1000" height="500"/><hp:lineShape color="#0000FF" width="33" style="DOT"/><hc:fillBrush><hc:gradation type="LINEAR" angle="90" centerX="50" centerY="20"><hc:color value="#FF0000"/><hc:color value="#FF0002"/></hc:gradation></hc:fillBrush><hp:drawText><hp:subList vertAlign="CENTER">{inner}</hp:subList><hp:textMargin left="50" right="100" top="150" bottom="200"/></hp:drawText><hc:pt0 x="0" y="0"/><hc:pt1 x="1000" y="0"/><hc:pt2 x="1000" y="500"/><hc:pt3 x="0" y="500"/>{pos}</hp:rect>"##
        );
        let line = format!(
            r##"<hp:line><hp:orgSz width="1000" height="0"/><hp:lineShape style="NONE" headStyle="EMPTY_BOX" tailStyle="ARROW" headfill="1" tailfill="0"/><hp:shadow type="PARELLEL_RIGHTTOP" color="#A0BEE0" offsetX="283" offsetY="283" alpha="10"/><hc:startPt x="1000" y="0"/><hc:endPt x="0" y="0"/>{pos}</hp:line>"##
        );
        let body = p(&format!("<hp:t>밖</hp:t>{rect}{line}"));
        let file = Hwpx::open(file(&[&body], "")).unwrap();
        let mut d = file.document().clone();
        let shapes: Vec<_> = d.styles.images.values().cloned().collect();
        assert_eq!((shapes[0].width, shapes[0].height), (1000, 500));
        let [rect, line] = [0, 1].map(|i| shapes[i].shape.clone().unwrap());
        let corners = |points: &[(i32, i32)], is_closed| Outline::Corners {
            points: points.to_vec(),
            is_closed,
        };
        let whole = [(0, 0), (21600, 0), (21600, 21600), (0, 21600)];
        assert_eq!(rect.outline, corners(&whole, true));
        assert_eq!(rect.fill, Some(0xFF_0001));
        let gradient = Gradient {
            colors: vec![0xFF_0000, 0xFF_0002],
            angle: 90,
            center: (50, 20),
        };
        assert_eq!((rect.gradient, rect.dashes), (Some(gradient), vec![8, 4]));
        let border = Border {
            width: 33,
            color: 0xFF,
        };
        assert_eq!((rect.line, rect.align), (Some(border), CellAlign::Center));
        let m = rect.margins;
        assert_eq!([m.top, m.right, m.bottom, m.left], [30, 20, 40, 10]);
        assert_eq!(texts(&rect.text.unwrap()), ["안"]);
        assert_eq!(line.outline, corners(&[(21600, 0), (0, 0)], false));
        assert_eq!((line.line, line.fill), (None, None));
        let shadow = Shadow {
            x: 850,
            y: -284,
            color: 0xA0_BEE0,
            clear: 10,
        };
        assert_eq!((rect.shadow, line.shadow), (None, Some(shadow)));
        let tip = |kind, is_filled| Some(Tip { kind, is_filled });
        assert_eq!(
            line.tips,
            [tip(TipKind::Box, true), tip(TipKind::Arrow, false)]
        );

        let node = d.paragraphs()[0].id;
        assert_eq!(d.paragraphs().len(), 1);
        let text = "바깥".into();
        let range = 0..1;
        d.apply(Op::ReplaceText { node, range, text }).unwrap();
        let saved = Hwpx::open(file.save(&d).unwrap()).unwrap();
        assert!(saved.xml.contains("바깥") && saved.xml.contains(&inner));
    }

    #[test]
    fn reads_equations() {
        let equation = r##"<hp:equation baseLine="61" textColor="#0000FF" baseUnit="1100"><hp:sz width="3825" height="3310"/><hp:pos treatAsChar="1"/><hp:script>a &lt; {1} over {2}</hp:script></hp:equation>"##;
        let file = Hwpx::open(file(&[&p(equation)], "")).unwrap();
        let image = file.document().styles.images.values().next().unwrap();
        assert_eq!((image.width, image.height), (765, 662));
        let expected = Equation {
            script: "a < {1} over {2}".into(),
            size: 1100,
            color: 0xFF,
            baseline: 61,
        };
        assert_eq!(image.shape.as_ref().unwrap().equation, Some(expected));
    }

    #[test]
    fn corners_of_rectangles_are_rounded() {
        let square = [(0, 0), (21600, 0), (21600, 21600), (0, 21600)];
        // Twice as wide as high, so half of the height is a quarter of the width.
        let points = rounded(&square, (1000., 500.), 50);
        assert_eq!((points[0], points[8]), ((0, 10800), (5400, 0)));
        assert_eq!((points[9], points[17]), ((16200, 0), (21600, 10800)));
        assert_eq!(points[4], (1582, 3163));
        assert_eq!(points.len(), 36);
        // More than a half circle is not possible.
        assert_eq!(rounded(&square, (1000., 500.), u32::MAX), points);
        assert_eq!(rounded(&[(5, 5)], (1., 1.), 20), [(5, 5); 9]);

        let rect = r#"<hp:rect ratio="50"><hp:orgSz width="1000" height="500"/><hc:pt0 x="0" y="0"/><hc:pt1 x="1000" y="0"/><hc:pt2 x="1000" y="500"/><hc:pt3 x="0" y="500"/><hp:sz width="5000" height="2500"/><hp:pos treatAsChar="1"/></hp:rect>"#;
        let file = Hwpx::open(file(&[&p(rect)], "")).unwrap();
        let image = file.document().styles.images.values().next().unwrap();
        let outline = image.shape.clone().unwrap().outline;
        let is_closed = true;
        assert_eq!(outline, Outline::Corners { points, is_closed });
    }

    #[test]
    fn open_polygons_are_filled_and_open_curves_are_not() {
        let read = |kind: &str, body: &str| {
            let shape = format!(
                r##"<hp:{kind}><hp:orgSz width="1000" height="500"/><hc:fillBrush><hc:winBrush faceColor="#A0BEE0"/></hc:fillBrush>{body}<hp:sz width="5000" height="2500"/><hp:pos treatAsChar="1"/></hp:{kind}>"##
            );
            let file = Hwpx::open(file(&[&p(&shape)], "")).unwrap();
            let image = file.document().styles.images.values().next().unwrap();
            let shape = image.shape.clone().unwrap();
            let Outline::Corners { is_closed, .. } = shape.outline else {
                panic!("no corners");
            };
            (is_closed, shape.fill)
        };
        let open = r#"<hc:pt x="0" y="0"/><hc:pt x="1000" y="0"/><hc:pt x="1000" y="500"/>"#;
        let closed = format!(r#"{open}<hc:pt x="0" y="0"/>"#);
        let blue = Some(0xA0_BEE0);
        assert_eq!(read("polygon", open), (false, blue));
        assert_eq!(read("polygon", &closed), (true, blue));
        let curve = r#"<hp:seg type="LINE" x1="0" y1="0" x2="1000" y2="0"/><hp:seg type="LINE" x1="1000" y1="0" x2="1000" y2="500"/>"#;
        assert_eq!(read("curve", curve), (false, None));
    }

    #[test]
    fn pictures_that_fill_shapes_turn_with_them() {
        let filled = |mode: &str, matrix: &str| {
            let rect = format!(
                r##"<hp:rect><hp:orgSz width="1000" height="500"/>{matrix}<hc:fillBrush><hc:winBrush faceColor="#A0BEE0"/><hc:imgBrush mode="{mode}"><hc:img binaryItemIDRef="a"/></hc:imgBrush></hc:fillBrush><hc:pt0 x="0" y="0"/><hc:pt1 x="1000" y="0"/><hc:pt2 x="1000" y="500"/><hc:pt3 x="0" y="500"/><hp:sz width="5000" height="2500"/><hp:pos treatAsChar="1"/></hp:rect>"##
            );
            let file = Hwpx::open(file(&[&p(&rect)], "")).unwrap();
            let image = file.document().styles.images.values().next().unwrap();
            let shape = image.shape.clone().unwrap();
            assert_eq!(shape.fill, Some(0xA0_BEE0));
            shape.picture.map(|p| (p.data.to_vec(), p.corners))
        };
        let upright = [(0, 0), (21600, 0), (0, 21600)];
        assert_eq!(filled("TOTAL", ""), Some((b"data".to_vec(), upright)));
        assert_eq!(filled("TILE", ""), None);
        let turned = r#"<hp:renderingInfo><hc:rotMatrix e1="0" e2="-1" e3="0" e4="1" e5="0" e6="0"/></hp:renderingInfo>"#;
        let right = [(21600, 0), (21600, 21600), (0, 0)];
        assert_eq!(filled("TOTAL", turned), Some((b"data".to_vec(), right)));
    }

    #[test]
    fn shadows_push_floating_shapes_inwards() {
        let pos = r#"<hp:sz width="5000" height="2500"/><hp:pos treatAsChar="0" vertRelTo="PAPER" horzRelTo="PAPER" vertAlign="TOP" horzAlign="LEFT" vertOffset="1000" horzOffset="1000"/>"#;
        let rect = format!(
            r##"<hp:rect textWrap="IN_FRONT_OF_TEXT"><hp:orgSz width="1000" height="500"/><hp:shadow type="PARELLEL_RIGHTTOP" color="#A0BEE0" offsetX="283" offsetY="283" alpha="10"/>{pos}</hp:rect>"##
        );
        let file = Hwpx::open(file(&[&p(&rect)], "")).unwrap();
        let image = file.document().styles.images.values().next().unwrap();
        let float = image.float.unwrap();
        assert_eq!(
            (float.x.1, float.y.1),
            (Spot::Offset(200), Spot::Offset(256))
        );
        assert_eq!(image.room, [0; 4]);

        let margins = r#"<hp:outMargin left="50" right="100" top="150" bottom="4294967295"/>"#;
        let inline = rect.replace(r#"treatAsChar="0""#, r#"treatAsChar="1""#);
        let inline = inline.replace("</hp:rect>", &format!("{margins}</hp:rect>"));
        let file = Hwpx::open(self::file(&[&p(&inline)], "")).unwrap();
        let image = file.document().styles.images.values().next().unwrap();
        // The shadow lies 850 to the right and 284 above.
        assert_eq!((image.float, image.room), (None, [86, 190, 0, 10]));
    }

    #[test]
    fn curves_are_as_large_as_in_hangul() {
        let size = |points: &[(i32, i32)], straight: &[bool]| {
            let points = curve(points, straight);
            let side = |v: Vec<i32>| v.iter().max().unwrap() - v.iter().min().unwrap();
            let (x, y) = points.into_iter().unzip();
            (side(x), side(y))
        };
        // From a file whose curve is stored as 16636 by 21360.
        let closed = [
            (450, 6140),
            (8000, 11215),
            (2500, 19340),
            (14175, 20515),
            (15675, 8440),
            (2475, 15),
            (450, 6140),
        ];
        let (width, height) = size(&closed, &[]);
        assert!(width.abs_diff(16636) < 20 && height.abs_diff(21360) < 20);
        assert_eq!(curve(&closed, &[true; 6]), closed);
        // An open one ends without a bend, so points on a line stay on it.
        let line = curve(&[(0, 0), (160, 320), (320, 640)], &[]);
        assert_eq!(line.len(), 33);
        assert!(line.iter().all(|(x, y)| x * 2 == *y));
        assert_eq!(curve(&[(1, 2)], &[]), [(1, 2)]);
    }

    #[test]
    fn charts_show_what_older_readers_do() {
        let place = r#"<hp:sz width="5000" height="2500"/><hp:pos treatAsChar="1"/>"#;
        let switch = format!(
            r#"<hp:switch><hp:case><hp:chart>{place}</hp:chart></hp:case><hp:default><hp:pic><hc:img binaryItemIDRef="a"/>{place}</hp:pic></hp:default></hp:switch>"#
        );
        let file = Hwpx::open(file(&[&p(&switch)], "")).unwrap();
        let images: Vec<_> = file.document().styles.images.values().collect();
        assert_eq!((images.len(), images[0].width), (1, 1000));
    }

    #[test]
    fn videos_show_their_picture_and_a_button() {
        let read = |id: &str| {
            let video = format!(
                r#"<hp:video fileIDRef="b" imageIDRef="{id}"><hp:sz width="22500" height="15000"/><hp:pos treatAsChar="1"/></hp:video>"#
            );
            let file = Hwpx::open(file(&[&p(&video)], "")).unwrap();
            file.document().styles.images.values().next().cloned()
        };
        let video = read("a").unwrap();
        assert_eq!((video.width, video.height), (4500, 3000));
        let parts = &video.shape.as_ref().unwrap().parts;
        assert_eq!((parts.len(), &*parts[0].image.data), (3, &b"data"[..]));
        assert_eq!((parts[0].image.width, parts[0].image.height), (4500, 3000));
        // The ring stands in the middle.
        assert_eq!((parts[1].x, parts[1].y), (1830, 1080));
        assert!(read("missing").is_none());
    }

    #[test]
    fn reads_arcs_and_groups() {
        let pos = r#"<hp:sz width="5000" height="2500"/><hp:pos treatAsChar="1"/>"#;
        let arc = |kind: &str, pos: &str| {
            format!(
                r#"<hp:arc type="{kind}"><hp:orgSz width="1000" height="500"/><hc:center x="0" y="0"/><hc:ax1 x="0" y="500"/><hc:ax2 x="1000" y="0"/>{pos}</hp:arc>"#
            )
        };
        let matrices = r#"<hp:renderingInfo><hc:transMatrix e1="1" e3="500" e5="1" e6="100"/><hc:scaMatrix e1="2" e5="1"/><hc:rotMatrix e1="1" e5="1"/><hc:scaMatrix e1="0.5" e5="3"/><hc:rotMatrix e1="0" e2="-1" e4="1" e5="0"/></hp:renderingInfo>"#;
        let pic = format!(
            r#"<hp:pic><hp:orgSz width="1000" height="500"/>{matrices}<hc:img binaryItemIDRef="a"/></hp:pic>"#
        );
        let inner = format!("<hp:container>{}</hp:container>", arc("PIE", ""));
        let group = format!("<hp:container>{pic}{inner}{pos}</hp:container>");
        let body = p(&[arc("NORMAL", pos), arc("PIE", pos), group].concat());
        let file = Hwpx::open(file(&[&body], "")).unwrap();
        let images: Vec<_> = file.document().styles.images.values().collect();
        assert_eq!(images.len(), 3);
        let shapes: Vec<_> = images.iter().map(|i| i.shape.as_ref().unwrap()).collect();
        let corners = |shape: &Shape| match &shape.outline {
            Outline::Corners { points, is_closed } => (points.clone(), *is_closed),
            Outline::Ellipse => panic!("not an arc"),
        };
        let (points, is_closed) = corners(shapes[0]);
        assert_eq!((points[0], points[32]), ((0, 21600), (21600, 0)));
        // Halfway at 45 degrees.
        assert_eq!((points[16], is_closed), ((15274, 15274), false));
        let (points, is_closed) = corners(shapes[1]);
        assert_eq!((points[33], is_closed), ((0, 0), true));

        let parts = &shapes[2].parts;
        let place = |p: &Part| (p.x, p.y, p.image.width, p.image.height);
        // Turned by 90 degrees, it reaches 500 to the left of its place.
        assert_eq!(place(&parts[0]), (0, 20, 100, 600));
        assert_eq!(&*parts[0].image.data, b"data");
        assert_eq!(place(&parts[1]), (0, 0, 200, 100));
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn shapes_are_turned_and_sized_by_the_page() {
        let shape = |kind: &str, matrix: &str| {
            format!(
                r#"<hp:{kind}><hp:orgSz width="1000" height="500"/><hp:flip horizontal="1"/><hp:renderingInfo><hc:rotMatrix {matrix}/></hp:renderingInfo><hc:pt0 x="0" y="0"/><hc:pt1 x="1000" y="0"/><hc:pt2 x="1000" y="250"/><hp:sz width="5000" widthRelTo="COLUMN" height="1000" heightRelTo="PAPER"/><hp:pos treatAsChar="1"/></hp:{kind}>"#
            )
        };
        let turned = r#"e1="0" e2="-1" e3="500" e4="1" e5="0" e6="0""#;
        let shapes = [
            shape("rect", turned),
            shape("rect", r#"e1="1" e5="1""#),
            shape("ellipse", turned),
        ];
        let first = format!("<hp:run>{SETUP}</hp:run>");
        let body = format!("<hp:p>{first}<hp:run>{}</hp:run></hp:p>", shapes.concat());
        let file = Hwpx::open(file(&[&body], "")).unwrap();
        let images: Vec<_> = file.document().styles.images.values().collect();
        assert_eq!(images.len(), 3);
        let page = &file.document().styles.last_section;
        let inner = page.width - page.left - page.right;
        let size = (images[0].width, images[0].height);
        assert_eq!(size, (inner / 2, page.height / 10));
        let points = |i: usize| match &images[i].shape.as_ref().unwrap().outline {
            Outline::Corners { points, .. } => points.clone(),
            Outline::Ellipse => panic!("not turned"),
        };
        // A quarter to the right: the top left corner is at the top right.
        assert_eq!(points(0), [(21600, 0), (21600, 21600), (10800, 21600)]);
        assert_eq!(points(1), [(21600, 0), (0, 0), (0, 10800)]);
        assert_eq!((points(2)[0], points(2)[16]), ((10800, 21600), (0, 10800)));
    }

    #[test]
    fn reads_floating_images() {
        let pic = |wrap: &str, from: &str| {
            format!(
                r#"<hp:pic textWrap="{wrap}"><hc:img binaryItemIDRef="a"/><hp:sz width="5000" height="2500"/><hp:pos treatAsChar="0" vertRelTo="{from}" horzRelTo="COLUMN" vertAlign="TOP" horzAlign="CENTER" vertOffset="4294967196" horzOffset="0"/><hp:outMargin left="150" right="200" top="50" bottom="100"/></hp:pic>"#
            )
        };
        let pictures = [
            pic("BEHIND_TEXT", "PAPER"),
            pic("IN_FRONT_OF_TEXT", "PARA"),
            pic("TOP_AND_BOTTOM", "PARA"),
            pic("SQUARE", "PAPER"),
            pic(r#"SQUARE" textFlow="LEFT_ONLY"#, "PAPER"),
            pic(r#"SQUARE" textFlow="RIGHT_ONLY"#, "PAPER"),
            pic(r#"SQUARE" textFlow="LARGEST_ONLY"#, "PAPER"),
            pic("TOP_AND_BOTTOM", "PAPER"),
        ];
        let file = Hwpx::open(file(&[&p(&pictures.concat())], "")).unwrap();
        let images = file.document().styles.images.values();
        let found: Vec<_> = images.map(|image| image.float.unwrap()).collect();
        let float = |origin, wrap| Float {
            x: (Origin::Paragraph, Spot::Center),
            // 20 up, and 10 down for the margin.
            y: (origin, Spot::Offset(-10)),
            wrap,
        };
        assert_eq!(
            found,
            [
                float(Origin::Page, Wrap::Behind),
                float(Origin::Paragraph, Wrap::InFront),
                float(Origin::Paragraph, Wrap::Below(10, 20)),
                float(Origin::Page, Wrap::Around([10, 40, 20, 30])),
                float(Origin::Page, Wrap::Around([10, 31680, 20, 30])),
                float(Origin::Page, Wrap::Around([10, 40, 20, 31680])),
                float(Origin::Page, Wrap::AroundWidest([10, 40, 20, 30])),
                float(Origin::Page, Wrap::Around([10, 31680, 20, 31680])),
            ]
        );
    }

    #[test]
    fn edits_keep_everything_else() {
        let tab = r#"<hp:tab width="4000" leader="3" type="1"/>"#;
        let first = p(&format!("{SETUP}<hp:t>a{tab}b &amp; c</hp:t>"));
        let last = p("<hp:t>끝</hp:t>");
        let bytes = file(&[&format!("{first}{last}")], "");
        assert!(is_hwpx(bytes.clone()));
        let file = Hwpx::open(bytes.clone()).unwrap();
        assert_eq!(file.save(file.document()).unwrap(), bytes);
        assert_eq!(texts(file.document()), ["a\tb & c", "끝"]);

        let mut d = file.document().clone();
        let node = d.paragraphs()[0].id;
        let text = "<가>".into();
        d.apply(Op::ReplaceText {
            node,
            range: 0..1,
            text,
        })
        .unwrap();
        d.apply(Op::SplitParagraph {
            node,
            at: 3,
            new_node: NodeId(99),
        })
        .unwrap();
        let mut saved = Hwpx::open(file.save(&d).unwrap()).unwrap();
        assert_eq!(texts(saved.document()), texts(&d));
        assert_eq!(saved.xml.matches(SETUP).count(), 1);
        assert!(
            saved.xml.contains(tab) && saved.xml.contains(&last),
            "{}",
            saved.xml
        );
        assert_eq!(saved.document().styles.last_section, d.styles.last_section);
        assert_eq!(
            saved.package.part(PREVIEW).unwrap(),
            "<가>\r\n\tb & c\r\n끝\r\n"
        );
        assert_eq!(saved.header_part, "Contents/header.xml");
    }

    #[test]
    fn lists_are_counted_as_hangul_does() {
        let head = |level: usize, format: &str, text: &str| {
            format!(
                r#"<hh:paraHead start="1" level="{level}" autoIndent="1" textOffsetType="PERCENT" textOffset="50" numFormat="{format}" charPrIDRef="4294967295">{text}</hh:paraHead>"#
            )
        };
        let numbers = [
            head(1, "DIGIT", "^1."),
            head(2, "DIGIT", "^1.^2."),
            head(3, "DIGIT", "^N"),
            head(4, "HANGUL_SYLLABLE", "(^4)"),
        ];
        let lists = format!(
            r#"<hh:numberings><hh:numbering id="1" start="0">{}</hh:numbering></hh:numberings><hh:bullets><hh:bullet id="1" char="&#xF06C;"><hh:paraHead level="0" textOffset="50"/></hh:bullet></hh:bullets><hh:paraProperties "#,
            numbers.concat()
        );
        let mut formats = String::new();
        for (i, (kind, list, level)) in [
            ("NUMBER", 1, 0),
            ("NUMBER", 1, 1),
            ("NUMBER", 1, 2),
            ("NUMBER", 1, 3),
            ("BULLET", 1, 0),
            ("OUTLINE", 0, 0),
        ]
        .into_iter()
        .enumerate()
        {
            formats.push_str(&format!(
                r#"<hh:paraPr id="{}"><hh:align horizontal="LEFT"/><hh:heading type="{kind}" idRef="{list}" level="{level}"/></hh:paraPr>"#,
                i + 1
            ));
        }
        let header = HEADER.replace("<hh:paraProperties ", &lists).replace(
            "</hh:paraProperties>",
            &format!("{formats}</hh:paraProperties>"),
        );
        let setup = SETUP.replace("<hp:secPr>", r#"<hp:secPr outlineShapeIDRef="1">"#);
        let mut body = p(&setup);
        // The third level comes after a fourth one without a third.
        for format in [1, 2, 2, 1, 4, 4, 3, 4, 5, 6, 6] {
            let item = p("<hp:t>ab</hp:t>");
            let format = format!(r#"paraPrIDRef="{format}""#);
            body.push_str(&item.replace(r#"paraPrIDRef="0""#, &format));
        }
        let file = Hwpx::open(file_with(&header, &[&body], "")).unwrap();
        let shown = |d: &Document| -> Vec<String> {
            let labels = d.labels();
            let label = |p: &&Paragraph| labels.get(&p.id).map_or("-".into(), |l| l.text.clone());
            d.paragraphs().iter().map(label).collect()
        };
        let mut d = file.document().clone();
        assert_eq!(
            shown(&d),
            [
                "-", "1.", "1.1.", "1.2.", "2.", "(가)", "(나)", "2.1.2.", "(가)", "●", "1.", "2."
            ]
        );
        let node = d.paragraphs()[1].id;
        let label = d.labels()[&node].clone();
        assert_eq!((label.gap, label.hangs), (Gap::Percent(50), true));
        assert_eq!(label.format.half_points, Some(20));

        // Changed and split paragraphs stay in their list when saved.
        let format = ParagraphFormat {
            align: Some(Align::Center),
            ..ParagraphFormat::default()
        };
        d.apply(Op::FormatParagraph { node, format }).unwrap();
        d.apply(Op::SplitParagraph {
            node,
            at: 1,
            new_node: NodeId(99),
        })
        .unwrap();
        assert_eq!(shown(&d)[1..4], ["1.", "2.", "2.1."]);
        let saved = Hwpx::open(file.save(&d).unwrap()).unwrap();
        assert_eq!(shown(saved.document()), shown(&d));
    }

    #[test]
    fn changed_formats_are_added_to_the_header() {
        let file = Hwpx::open(file(&[&p("<hp:t>가나</hp:t>")], "")).unwrap();
        let mut d = file.document().clone();
        let before = d.styles.layout(d.paragraphs()[0]);
        assert_eq!(before.indent_left, Some(300));
        assert_eq!(before.first_line, Some(-200));
        assert_eq!(before.line_spacing, Some(LineSpacing::Multiple(384)));
        let node = d.paragraphs()[0].id;
        let changes = CharFormat {
            bold: Some(true),
            strike: Some(true),
            color: Some(0xC0_0000),
            half_points: Some(30),
            east_asian_font: Some("A & \"B\"".into()),
            ..CharFormat::default()
        };
        d.apply(Op::Format {
            node,
            range: 0..1,
            changes,
        })
        .unwrap();
        let format = ParagraphFormat {
            align: Some(Align::Center),
            indent_left: Some(720),
            space_after: Some(240),
            line_spacing: Some(LineSpacing::Exactly(400)),
            ..ParagraphFormat::default()
        };
        d.apply(Op::FormatParagraph { node, format }).unwrap();
        let saved = Hwpx::open(file.save(&d).unwrap()).unwrap();
        let look = |d: &Document| {
            let p = d.paragraphs()[0].clone();
            let runs = p.inlines.iter().filter_map(|i| match i {
                Inline::Text { text, format } => Some((text.clone(), d.styles.resolve(&p, format))),
                Inline::Opaque { .. } => None,
            });
            (d.styles.layout(&p), runs.collect::<Vec<_>>())
        };
        assert_eq!(look(saved.document()), look(&d));
        assert_eq!(saved.header.chars.len(), 2);

        // Less indent than the first line hangs out takes the first line along.
        let format = ParagraphFormat {
            indent_left: Some(100),
            ..ParagraphFormat::default()
        };
        d.apply(Op::FormatParagraph { node, format }).unwrap();
        let hung = Hwpx::open(file.save(&d).unwrap()).unwrap();
        let hung = look(hung.document()).0;
        assert_eq!((hung.indent_left, hung.first_line), (Some(100), Some(-100)));
        assert_eq!(saved.header.chars["0"], file.header.chars["0"]);
    }

    #[test]
    fn reads_tables_and_sections_and_edits_cells() {
        let cell = |row: usize, col: usize, rows: usize, text: &str| {
            let text = p(&format!("<hp:t>{text}</hp:t>"));
            format!(
                r#"<hp:tc header="0"><hp:subList>{text}</hp:subList><hp:cellAddr colAddr="{col}" rowAddr="{row}"/><hp:cellSpan colSpan="1" rowSpan="{rows}"/><hp:cellSz width="5000" height="1"/></hp:tc>"#
            )
        };
        let (a, b, c) = (cell(0, 0, 2, "a"), cell(0, 1, 1, "b"), cell(1, 1, 1, "c"));
        let table = format!(
            r#"<hp:tbl pageBreak="CELL" repeatHeader="1"><hp:tr>{a}{b}</hp:tr><hp:tr>{c}</hp:tr></hp:tbl>"#
        );
        let first = format!("{}{}", p(&format!("{SETUP}<hp:t>x</hp:t>")), p(&table));
        let second = p(&format!("{SETUP}<hp:t>y</hp:t>"));
        let file = Hwpx::open(file(&[&first, &second], "")).unwrap();
        let mut d = file.document().clone();
        let section = d.styles.last_section;
        assert_eq!((section.width, section.top), (11905, 1333));
        assert_eq!(d.styles.sections.len(), 1);
        let table = d.blocks.iter().find_map(|b| match &**b {
            Block::Table(t) => Some(t),
            Block::Paragraph(_) => None,
        });
        let table = table.unwrap();
        assert_eq!(table.columns, [1000, 1000]);
        assert!(
            table
                .cells()
                .map(|c| c.continues)
                .eq([false, false, true, false])
        );

        let find =
            |d: &Document, text: &str| d.paragraphs().iter().find(|p| p.text() == text).unwrap().id;
        for (old, new) in [("c", "셀"), ("y", "둘째")] {
            let node = find(&d, old);
            d.apply(Op::ReplaceText {
                node,
                range: 0..1,
                text: new.into(),
            })
            .unwrap();
        }
        let saved = Hwpx::open(file.save(&d).unwrap()).unwrap();
        assert_eq!(texts(saved.document()), texts(&d));
        assert!(saved.xml.contains(&a) && saved.xml.contains(&b));
    }

    #[test]
    fn merged_cells_give_the_sizes_others_leave_open() {
        let cells = vec![(0, 2, 12685), (2, 1, 6341), (0, 1, 6344), (1, 2, 12685)];
        assert_eq!(tracks(cells), [1268, 1268, 1268]);
        assert_eq!(tracks(vec![(0, 2, 1000), (3, 1, 50)]), [100, 100, 0, 10]);
        assert_eq!(tracks(vec![(0, 1, 500), (0, 2, 100)]), [100, 0]);
    }

    #[test]
    fn rejects_what_it_cannot_store_or_read() {
        let body = p("<hp:t>a</hp:t>");
        let locked = Hwpx::open(file(&[&body], "<m><encryption-data/></m>"));
        assert!(matches!(locked, Err(HwpxError::Encrypted)));
        assert!(Hwpx::open(file(&["<hp:p>"], "")).is_err());
        assert!(Hwpx::open(file(&[], "")).is_err());

        let file = Hwpx::open(file(&[&body], "")).unwrap();
        let mut d = file.document().clone();
        let node = d.paragraphs()[0].id;
        d.apply(Op::ReplaceText {
            node,
            range: 0..0,
            text: "\u{1}".into(),
        })
        .unwrap();
        assert!(matches!(file.save(&d), Err(HwpxError::InvalidCharacter(1))));
    }
}
