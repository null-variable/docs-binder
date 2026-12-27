//! Format-independent document model. Snapshots share unchanged blocks through `Arc`.

pub mod grid;
mod lists;

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

pub use lists::{Gap, LEVELS, Label, List, ListItem, ListLevel, NumberStyle, symbols};

/// Stands in for a visible object (image, field, ...) in paragraph text.
pub const OBJECT: char = '\u{FFFC}';

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct NodeId(pub u64);

/// Byte range in the source part the node was parsed from.
pub type SourceSpan = Range<usize>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub version: u64,
    pub blocks: Vec<Arc<Block>>,
    pub styles: Arc<Styles>,
}

/// Whether text is small and raised or lowered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Script {
    Normal,
    Super,
    Sub,
}

/// Character formatting. `None` leaves the value to the style below.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharFormat {
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strike: Option<bool>,
    /// 0xRRGGBB
    pub color: Option<u32>,
    pub half_points: Option<u32>,
    /// Font name for Latin text, as the document has it.
    pub latin_font: Option<Arc<str>>,
    /// Font name for Korean, Chinese and Japanese text.
    pub east_asian_font: Option<Arc<str>>,
    /// Width of the characters in percent of what the font has.
    pub stretch: Option<u32>,
    /// Added after each character, in twips.
    pub letter_spacing: Option<i32>,
    /// Whether spaces are half as wide as the text is high, whatever the font has.
    pub half_spaces: Option<bool>,
    pub script: Option<Script>,
}

impl CharFormat {
    /// This format with the values that `over` sets replaced.
    pub fn with(self, over: Self) -> Self {
        Self {
            bold: over.bold.or(self.bold),
            italic: over.italic.or(self.italic),
            underline: over.underline.or(self.underline),
            strike: over.strike.or(self.strike),
            color: over.color.or(self.color),
            half_points: over.half_points.or(self.half_points),
            latin_font: over.latin_font.or(self.latin_font),
            east_asian_font: over.east_asian_font.or(self.east_asian_font),
            stretch: over.stretch.or(self.stretch),
            letter_spacing: over.letter_spacing.or(self.letter_spacing),
            half_spaces: over.half_spaces.or(self.half_spaces),
            script: over.script.or(self.script),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineSpacing {
    /// In 240ths of a single line.
    Multiple(u32),
    AtLeast(u32),
    Exactly(u32),
}

/// What stands at a tab stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabAlign {
    Left,
    Center,
    Right,
    /// The decimal point.
    Decimal,
    /// Takes away the stop that a style below has here.
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabStop {
    /// Twips from the left edge of the paragraph's area.
    pub at: i32,
    pub align: TabAlign,
    /// Repeated in the room the tab takes.
    pub leader: Option<char>,
}

/// Paragraph formatting. `None` leaves the value to the style below. Lengths are in twips,
/// 1/20 of a point.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParagraphFormat {
    pub align: Option<Align>,
    pub space_before: Option<u32>,
    pub space_after: Option<u32>,
    pub indent_left: Option<u32>,
    pub indent_right: Option<u32>,
    /// Added to the left indent in the first line. Negative when the first line hangs out.
    pub first_line: Option<i32>,
    pub line_spacing: Option<LineSpacing>,
    /// Stays on one page with the start of what follows.
    pub keep_next: Option<bool>,
    /// Is not divided between pages.
    pub keep_lines: Option<bool>,
    pub page_break_before: Option<bool>,
    /// Leaves no first or last line alone on a page. `None` is what the profile does.
    pub widow_control: Option<bool>,
    /// Lines may end inside of Korean words.
    pub break_words: Option<bool>,
    /// By position. They add to those of the style below.
    #[serde(default)]
    pub tabs: Vec<TabStop>,
}

impl ParagraphFormat {
    /// This format with the values that `over` sets replaced.
    pub fn with(self, over: Self) -> Self {
        let mut tabs = self.tabs;
        if !over.tabs.is_empty() {
            tabs.retain(|tab| over.tabs.iter().all(|o| o.at != tab.at));
            tabs.extend(over.tabs);
            tabs.sort_by_key(|tab| tab.at);
        }
        Self {
            tabs,
            align: over.align.or(self.align),
            space_before: over.space_before.or(self.space_before),
            space_after: over.space_after.or(self.space_after),
            indent_left: over.indent_left.or(self.indent_left),
            indent_right: over.indent_right.or(self.indent_right),
            first_line: over.first_line.or(self.first_line),
            line_spacing: over.line_spacing.or(self.line_spacing),
            keep_next: over.keep_next.or(self.keep_next),
            keep_lines: over.keep_lines.or(self.keep_lines),
            page_break_before: over.page_break_before.or(self.page_break_before),
            widow_control: over.widow_control.or(self.widow_control),
            break_words: over.break_words.or(self.break_words),
        }
    }
}

/// Page setup of a section. Lengths are in twips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section {
    pub width: u32,
    pub height: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
    /// Goes on below the section before it instead of on a new page.
    pub continuous: bool,
    /// From the top of the page to the header, and from the footer to the bottom.
    pub header: u32,
    pub footer: u32,
    pub headers: Running,
    pub footers: Running,
    /// The body keeps its place even if the header or the footer needs more room.
    pub overlaps: [bool; 2],
    /// The first page has its own header and footer.
    pub has_first: bool,
    /// Page numbers that stand next to the header and the footer, set apart from their text.
    pub page_numbers: [Running; 2],
    /// The first page shows no header, no footer or no page number.
    pub hides_first: [bool; 3],
    /// Number of the first page, unless it goes on counting.
    pub first_number: Option<u32>,
    pub numbers: NumberStyle,
}

/// The headers or the footers of a section, as places in `Styles::running`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Running {
    pub first: Option<usize>,
    pub even: Option<usize>,
    pub odd: Option<usize>,
}

/// What a block changes about the page it starts on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageChange {
    /// The page shows no header, no footer or no page number.
    pub hides: [bool; 3],
    /// Number of the page, from which the next ones go on counting.
    pub number: Option<u32>,
    /// The headers, footers and page numbers from this page to the end of the section. The rest of
    /// the setup stays as it is.
    pub section: Option<Section>,
}

/// A number that depends on the page it is shown on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// In its own style, or in that of the section.
    Page(Option<NumberStyle>),
    PageCount,
}

impl Default for Section {
    /// US Letter with margins of one inch, which Word uses when the file says nothing.
    fn default() -> Self {
        Self {
            width: 12240,
            height: 15840,
            top: 1440,
            right: 1440,
            bottom: 1440,
            left: 1440,
            continuous: false,
            header: 720,
            footer: 720,
            headers: Running::default(),
            footers: Running::default(),
            overlaps: [false; 2],
            has_first: false,
            page_numbers: [Running::default(); 2],
            hides_first: [false; 3],
            first_number: None,
            numbers: NumberStyle::Decimal,
        }
    }
}

/// Formatting of a piece of text: what the file says, and what was changed since.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFormat {
    /// Source run properties.
    pub source: Option<SourceSpan>,
    pub changes: CharFormat,
}

/// Whose rules lay out the document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Profile {
    #[default]
    Word,
    Hwp,
}

/// Where a floating picture is measured from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    Page,
    /// The area within the margins of the page.
    Margins,
    /// The paragraph it belongs to.
    Paragraph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Spot {
    /// Twips to the right or down.
    Offset(i32),
    Start,
    Center,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wrap {
    InFront,
    Behind,
    /// Text goes on below, with this room above and below the picture in twips.
    Below(u32, u32),
    /// Text goes on next to it, with this room above, to the right, below and to the left in twips.
    Around([u32; 4]),
    /// The same, but only on the side with the most room.
    AroundWidest([u32; 4]),
}

/// Place of a picture that does not stand in the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Float {
    pub x: (Origin, Spot),
    pub y: (Origin, Spot),
    pub wrap: Wrap,
}

/// The corners of a drawn shape, in 1/21,600 of its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outline {
    Ellipse,
    /// Joined by straight lines, and with the first one again when it is closed.
    Corners {
        points: Vec<(i32, i32)>,
        is_closed: bool,
    },
}

/// Colors that change from a line through the center to the edges on both of its sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gradient {
    /// 0xRRGGBB, from the center to the edges.
    pub colors: Vec<u32>,
    /// Degrees, 0 for a level line.
    pub angle: i32,
    /// Percent of the width and the height.
    pub center: (u32, u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipKind {
    Arrow,
    /// Two strokes without a back.
    Spear,
    ConcaveArrow,
    Diamond,
    Circle,
    Box,
}

/// What an open line ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tip {
    pub kind: TipKind,
    /// White inside when it is not.
    pub is_filled: bool,
}

/// The same shape in one color, drawn behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shadow {
    /// To the right and down, in 1/7200 inch.
    pub x: i32,
    pub y: i32,
    /// 0xRRGGBB
    pub color: u32,
    /// 0 is solid and 255 invisible.
    pub clear: u8,
}

/// A picture that fills a shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filling {
    /// The file as it is stored.
    pub data: Arc<[u8]>,
    /// Where its top left, top right and bottom left corners are, in 1/21,600 of the size of the shape.
    pub corners: [(i32, i32); 3],
}

/// An equation as its editor in Hangul stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Equation {
    pub script: String,
    /// Text size in 1/100 pt.
    pub size: u32,
    /// 0xRRGGBB
    pub color: u32,
    /// Where the baseline is, in percent of the height from the top.
    pub baseline: u32,
}

/// What is drawn instead of the file of a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    pub outline: Outline,
    /// 0xRRGGBB
    pub fill: Option<u32>,
    /// Drawn instead of `fill`, which has its middle color.
    pub gradient: Option<Gradient>,
    /// Drawn over `fill`.
    pub picture: Option<Filling>,
    pub line: Option<Border>,
    /// Lengths that are drawn and left out in turns, in widths of the line. Empty for a solid one.
    pub dashes: Vec<u32>,
    /// At the first and the last point of an open outline.
    pub tips: [Option<Tip>; 2],
    pub shadow: Option<Shadow>,
    /// Has its own styles, as headers do.
    // shortcut: text in shapes is only shown, put it into the document when it has to be edited
    pub text: Option<Arc<Document>>,
    pub align: CellAlign,
    pub margins: CellMargins,
    /// What a group consists of, from back to front.
    pub parts: Vec<Part>,
    pub equation: Option<Equation>,
}

/// A picture or shape in a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Twips from the left and top edge of the group.
    pub x: i32,
    pub y: i32,
    pub image: Arc<Image>,
}

/// A picture that stands in the text like a character, unless it floats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Start of its source, which tells the images of a document apart.
    pub id: usize,
    /// Shown size in twips.
    pub width: u32,
    pub height: u32,
    /// Parts cut off at the left, top, right and bottom, in 1/100,000 of the whole picture.
    pub crop: [u32; 4],
    pub float: Option<Float>,
    /// Kept free above, right, below and left of it in the text, in twips. Floating pictures have theirs in `float`.
    pub room: [u32; 4],
    /// Corners of the outline that text follows, in 1/21,600 of the shown size. Empty for the whole box.
    pub contour: Vec<(i32, i32)>,
    /// The file as it is stored, empty for a shape.
    pub data: Arc<[u8]>,
    pub shape: Option<Shape>,
}

impl std::hash::Hash for Image {
    /// Leaves out the data, the contour and the shape, which are large and belong to the id.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.id, self.width, self.height, self.crop).hash(state);
        (self.float, self.room).hash(state);
    }
}

/// Formatting of the opened file, for display only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Styles {
    pub profile: Profile,
    /// Distance in twips between the tab stops that every paragraph has.
    pub default_tab: Option<u32>,
    /// Whether Word adds up the spaces between two paragraphs instead of using the larger one.
    pub adds_spaces: bool,
    /// For paragraphs without a known style.
    pub default: CharFormat,
    pub paragraphs: BTreeMap<String, CharFormat>,
    /// Instead of the style for paragraphs in tables whose design formats text, by the start of
    /// `Paragraph::source`.
    pub in_tables: BTreeMap<usize, CharFormat>,
    /// By the start of `RunFormat::source`.
    pub runs: BTreeMap<usize, CharFormat>,
    /// For paragraphs without a known style.
    pub default_layout: ParagraphFormat,
    /// By paragraph style.
    pub layouts: BTreeMap<String, ParagraphFormat>,
    /// What paragraphs set themselves, by the start of `Paragraph::source`.
    pub own_layouts: BTreeMap<usize, ParagraphFormat>,
    /// Sections that end in a paragraph, by the start of its `Paragraph::source`.
    pub sections: BTreeMap<usize, Section>,
    pub last_section: Section,
    /// Headers and footers. Each has its own styles, as the places in its source are its own.
    pub running: Vec<Arc<Document>>,
    /// Where headers and footers stand in their room, by their place in `running`. Others stand at
    /// the edge of the page.
    pub running_aligns: BTreeMap<usize, CellAlign>,
    /// Fields by the start of the object that opens them.
    // shortcut: text of Word documents shows the saved number, count there when an edit moves such a field
    pub fields: BTreeMap<usize, Field>,
    /// Objects that are page breaks, by the start of their source.
    pub page_breaks: BTreeSet<usize>,
    /// Objects that are pictures, by the start of their source.
    pub images: BTreeMap<usize, Arc<Image>>,
    /// Paragraphs that start a new page, by the start of `Paragraph::source`.
    pub breaks_before: BTreeSet<usize>,
    /// By the paragraph or the table.
    pub page_changes: BTreeMap<NodeId, PageChange>,
    /// Paragraphs in `page_changes` by the start of their first object, which is still there after
    /// they were merged into another.
    pub page_marks: BTreeMap<usize, NodeId>,
    pub lists: BTreeMap<u32, List>,
    /// Paragraphs in lists, by the start of `Paragraph::source`.
    pub list_items: BTreeMap<usize, ListItem>,
}

impl Styles {
    pub fn layout(&self, p: &Paragraph) -> ParagraphFormat {
        let base = p.style.as_ref().and_then(|s| self.layouts.get(s));
        let own = self.own_layouts.get(&p.source.start);
        base.unwrap_or(&self.default_layout)
            .clone()
            .with(own.cloned().unwrap_or_default())
            .with(p.format.clone())
    }

    /// The format of text in this paragraph.
    pub fn resolve(&self, p: &Paragraph, run: &RunFormat) -> CharFormat {
        let style = || p.style.as_ref().and_then(|s| self.paragraphs.get(s));
        let base = self.in_tables.get(&p.source.start).or_else(style);
        let source = run.source.as_ref().and_then(|r| self.runs.get(&r.start));
        base.unwrap_or(&self.default)
            .clone()
            .with(source.cloned().unwrap_or_default())
            .with(run.changes.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Paragraph(Paragraph),
    Table(Table),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paragraph {
    pub id: NodeId,
    pub style: Option<String>,
    pub inlines: Vec<Inline>,
    /// Halves of a split paragraph share their source.
    pub source: SourceSpan,
    /// Source position of the element that holds it. Only paragraphs in the same one can be merged.
    pub parent: usize,
    /// A section break follows and is stored in this paragraph.
    pub ends_section: bool,
    /// Set since the file was opened. `None` leaves what the file says.
    pub format: ParagraphFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub id: NodeId,
    /// Widths of the grid columns in twips, as far as the file gives them.
    pub columns: Vec<u32>,
    pub rows: Vec<Row>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// Shown again at the top of every page the table goes on to.
    pub is_header: bool,
    /// Moves to the next page as a whole instead of being split.
    pub keep_whole: bool,
    /// The least height in twips.
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Border {
    /// In 1/100 pt.
    pub width: u32,
    /// 0xRRGGBB
    pub color: u32,
}

/// Lines around a cell. Where two cells meet, the wider one is shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellBorders {
    pub top: Option<Border>,
    pub right: Option<Border>,
    pub bottom: Option<Border>,
    pub left: Option<Border>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CellAlign {
    #[default]
    Top,
    Center,
    Bottom,
}

/// Room between the sides of a cell and its text, in twips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellMargins {
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

impl Default for CellMargins {
    /// What Word uses when the file says nothing.
    fn default() -> Self {
        Self {
            top: 0,
            right: 108,
            bottom: 0,
            left: 108,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub blocks: Vec<Arc<Block>>,
    /// How many grid columns it covers, at least 1.
    pub span: usize,
    /// Merged with the cell above it.
    pub continues: bool,
    pub align: CellAlign,
    pub margins: CellMargins,
    pub borders: CellBorders,
    /// Background as 0xRRGGBB.
    pub fill: Option<u32>,
}

impl Table {
    pub fn cells(&self) -> impl Iterator<Item = &Cell> {
        self.rows.iter().flat_map(|row| &row.cells)
    }

    fn cells_mut(&mut self) -> impl Iterator<Item = &mut Cell> {
        self.rows.iter_mut().flat_map(|row| &mut row.cells)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Inline {
    Text {
        text: String,
        format: RunFormat,
    },
    /// Content the codec does not interpret, written back verbatim.
    Opaque {
        source: SourceSpan,
        kind: OpaqueKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpaqueKind {
    /// Seen by the user, such as an image.
    Object,
    Hidden,
    /// Start and end of a link or field, which must stay in one paragraph.
    Open,
    Close,
}

impl Inline {
    /// Length in the paragraph text.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        match self {
            Inline::Text { text, .. } => text.len(),
            Inline::Opaque {
                kind: OpaqueKind::Object,
                ..
            } => OBJECT.len_utf8(),
            Inline::Opaque { .. } => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// Replaces a range of grapheme clusters. An empty range inserts, empty text deletes.
    ReplaceText {
        node: NodeId,
        range: Range<usize>,
        text: String,
    },
    /// Sets the given values on a range of grapheme clusters.
    Format {
        node: NodeId,
        range: Range<usize>,
        changes: CharFormat,
    },
    /// Restores exact paragraph content. This is the inverse of every text and format edit.
    SetInlines { node: NodeId, inlines: Vec<Inline> },
    /// Replaces all that was set on a paragraph since the file was opened. Its inverse is the same op.
    FormatParagraph {
        node: NodeId,
        format: ParagraphFormat,
    },
    /// Moves the text from grapheme cluster `at` on into a new paragraph after this one.
    SplitParagraph {
        node: NodeId,
        at: usize,
        new_node: NodeId,
    },
    /// Joins a paragraph with the one right after it.
    MergeParagraphs { node: NodeId, next: NodeId },
    /// Restores exact paragraphs. This is the inverse of splitting and merging.
    ReplaceParagraphs {
        nodes: Vec<NodeId>,
        paragraphs: Vec<Paragraph>,
    },
}

impl Op {
    /// Every paragraph the op changes, adds or removes.
    pub fn nodes(&self) -> Vec<NodeId> {
        match self {
            Op::ReplaceText { node, .. }
            | Op::Format { node, .. }
            | Op::SetInlines { node, .. }
            | Op::FormatParagraph { node, .. } => vec![*node],
            Op::SplitParagraph { node, new_node, .. } => vec![*node, *new_node],
            Op::MergeParagraphs { node, next } => vec![*node, *next],
            Op::ReplaceParagraphs { nodes, paragraphs } => {
                let new = paragraphs.iter().map(|p| p.id);
                nodes.iter().copied().chain(new).collect()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    #[error("node {} does not exist or is not a paragraph", .0.0)]
    NoSuchParagraph(NodeId),
    #[error("range {start}..{end} is outside the paragraph ({len} characters)")]
    OutOfRange {
        start: usize,
        end: usize,
        len: usize,
    },
    #[error("a paragraph cannot be split inside a link or field")]
    SplitInside,
    #[error("paragraph {} does not directly follow the one before it", .0.0)]
    NotAdjacent(NodeId),
    #[error(
        "these paragraphs cannot be joined because a section break or form control separates them"
    )]
    Separated,
}

impl Field {
    /// `style` is that of the section.
    pub fn show(self, (page, style): (u32, NumberStyle), count: usize) -> String {
        match self {
            Self::Page(own) => own.unwrap_or(style).show(page),
            Self::PageCount => count.to_string(),
        }
    }
}

impl Document {
    /// The document with these numbers in its fields, for display.
    pub fn with_fields(&self, (page, style): (u32, NumberStyle), count: usize) -> Self {
        fn walk(blocks: &mut [Arc<Block>], show: &impl Fn(&mut Paragraph)) {
            for block in blocks {
                match Arc::make_mut(block) {
                    Block::Paragraph(p) => show(p),
                    Block::Table(t) => {
                        let cells = t.rows.iter_mut().flat_map(|row| &mut row.cells);
                        cells.for_each(|cell| walk(&mut cell.blocks, show));
                    }
                }
            }
        }
        let mut out = self.clone();
        if self.styles.fields.is_empty() {
            return out;
        }
        walk(&mut out.blocks, &|p| {
            let mut inlines = Vec::new();
            let mut rest = std::mem::take(&mut p.inlines).into_iter();
            while let Some(inline) = rest.next() {
                let field = match &inline {
                    Inline::Opaque { source, kind } => {
                        let field = self.styles.fields.get(&source.start);
                        field.map(|field| (*field, *kind == OpaqueKind::Open))
                    }
                    Inline::Text { .. } => None,
                };
                inlines.push(inline);
                let Some((field, is_open)) = field else {
                    continue;
                };
                // The new text looks like the saved one, which it replaces.
                let mut format = None;
                let mut depth = usize::from(is_open);
                while depth > 0 {
                    match rest.next() {
                        Some(Inline::Text { format: f, .. }) => {
                            format.get_or_insert(f);
                        }
                        Some(Inline::Opaque { kind, .. }) => match kind {
                            OpaqueKind::Open => depth += 1,
                            OpaqueKind::Close => depth -= 1,
                            _ => {}
                        },
                        None => break,
                    }
                }
                inlines.push(Inline::Text {
                    text: field.show((page, style), count),
                    format: format.unwrap_or_default(),
                });
            }
            p.inlines = inlines;
        });
        out
    }

    /// Every paragraph in reading order, including those in table cells.
    pub fn paragraphs(&self) -> Vec<&Paragraph> {
        fn walk<'a>(blocks: &'a [Arc<Block>], out: &mut Vec<&'a Paragraph>) {
            for block in blocks {
                match &**block {
                    Block::Paragraph(p) => out.push(p),
                    Block::Table(t) => t.cells().for_each(|cell| walk(&cell.blocks, out)),
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.blocks, &mut out);
        out
    }

    pub fn paragraph(&self, id: NodeId) -> Option<&Paragraph> {
        self.blocks.iter().find_map(|b| b.paragraph(id))
    }

    /// The highest id in use.
    pub fn last_id(&self) -> NodeId {
        NodeId(self.blocks.iter().map(|b| b.last_id()).max().unwrap_or(0))
    }

    /// Applies `op` and returns its inverse. On error the document is unchanged.
    pub fn apply(&mut self, op: Op) -> Result<Op, EditError> {
        let get = |id| self.paragraph(id).ok_or(EditError::NoSuchParagraph(id));
        match op {
            Op::ReplaceText { node, range, text } => {
                let inlines = get(node)?.replaced(range, &text)?;
                self.set_inlines(node, inlines)
            }
            Op::Format {
                node,
                range,
                changes,
            } => {
                let inlines = get(node)?.formatted(range, changes)?;
                self.set_inlines(node, inlines)
            }
            Op::SetInlines { node, inlines } => self.set_inlines(node, inlines),
            Op::FormatParagraph { node, format } => {
                let paragraph = paragraph_mut(&mut self.blocks, node)
                    .ok_or(EditError::NoSuchParagraph(node))?;
                let format = std::mem::replace(&mut paragraph.format, format);
                Ok(Op::FormatParagraph { node, format })
            }
            Op::SplitParagraph { node, at, new_node } => {
                let halves = get(node)?.split(at, new_node)?;
                self.replace_paragraphs(&[node], halves.into())
            }
            Op::MergeParagraphs { node, next } => {
                let merged = get(node)?.merged(get(next)?);
                // Whether they are neighbours at all matters more than why they cannot be joined.
                self.check_adjacent(&[node, next])?;
                self.replace_paragraphs(&[node, next], vec![merged?])
            }
            Op::ReplaceParagraphs { nodes, paragraphs } => {
                self.replace_paragraphs(&nodes, paragraphs)
            }
        }
    }

    fn set_inlines(&mut self, node: NodeId, inlines: Vec<Inline>) -> Result<Op, EditError> {
        let paragraph =
            paragraph_mut(&mut self.blocks, node).ok_or(EditError::NoSuchParagraph(node))?;
        let inlines = std::mem::replace(&mut paragraph.inlines, inlines);
        Ok(Op::SetInlines { node, inlines })
    }

    fn check_adjacent(&mut self, nodes: &[NodeId]) -> Result<Vec<Paragraph>, EditError> {
        let first = *nodes.first().ok_or(EditError::Separated)?;
        let (blocks, i) =
            siblings_mut(&mut self.blocks, first).ok_or(EditError::NoSuchParagraph(first))?;
        nodes
            .iter()
            .enumerate()
            .map(|(k, id)| match blocks.get(i + k).map(|b| &**b) {
                Some(Block::Paragraph(p)) if p.id == *id => Ok(p.clone()),
                _ => Err(EditError::NotAdjacent(*id)),
            })
            .collect()
    }

    fn replace_paragraphs(
        &mut self,
        nodes: &[NodeId],
        new: Vec<Paragraph>,
    ) -> Result<Op, EditError> {
        let paragraphs = self.check_adjacent(nodes)?;
        let (blocks, i) =
            siblings_mut(&mut self.blocks, nodes[0]).ok_or(EditError::NoSuchParagraph(nodes[0]))?;
        let inverse = Op::ReplaceParagraphs {
            nodes: new.iter().map(|p| p.id).collect(),
            paragraphs,
        };
        blocks.splice(
            i..i + nodes.len(),
            new.into_iter().map(|p| Arc::new(Block::Paragraph(p))),
        );
        Ok(inverse)
    }
}

impl Block {
    fn last_id(&self) -> u64 {
        match self {
            Block::Paragraph(p) => p.id.0,
            Block::Table(t) => {
                let blocks = t.cells().flat_map(|cell| &cell.blocks);
                blocks.map(|b| b.last_id()).fold(t.id.0, u64::max)
            }
        }
    }

    pub fn paragraph(&self, id: NodeId) -> Option<&Paragraph> {
        match self {
            Block::Paragraph(p) => (p.id == id).then_some(p),
            Block::Table(t) => t
                .cells()
                .flat_map(|cell| &cell.blocks)
                .find_map(|b| b.paragraph(id)),
        }
    }
}

/// Copies only the blocks on the path to the paragraph.
fn paragraph_mut(blocks: &mut [Arc<Block>], id: NodeId) -> Option<&mut Paragraph> {
    let block = blocks.iter_mut().find(|b| b.paragraph(id).is_some())?;
    match Arc::make_mut(block) {
        Block::Paragraph(p) => Some(p),
        Block::Table(t) => t
            .cells_mut()
            .find_map(|cell| paragraph_mut(&mut cell.blocks, id)),
    }
}

/// The block list that directly holds the paragraph, and its index there.
fn siblings_mut(blocks: &mut Vec<Arc<Block>>, id: NodeId) -> Option<(&mut Vec<Arc<Block>>, usize)> {
    let i = blocks.iter().position(|b| b.paragraph(id).is_some())?;
    if matches!(&*blocks[i], Block::Paragraph(_)) {
        return Some((blocks, i));
    }
    match Arc::make_mut(&mut blocks[i]) {
        Block::Paragraph(_) => None,
        Block::Table(t) => t
            .cells_mut()
            .find_map(|cell| siblings_mut(&mut cell.blocks, id)),
    }
}

impl Paragraph {
    pub fn text(&self) -> String {
        let mut out = String::new();
        for inline in &self.inlines {
            match inline {
                Inline::Text { text, .. } => out.push_str(text),
                Inline::Opaque {
                    kind: OpaqueKind::Object,
                    ..
                } => out.push(OBJECT),
                Inline::Opaque { .. } => {}
            }
        }
        out
    }

    /// Byte offsets of the grapheme cluster boundaries in the text.
    fn bounds(&self) -> Vec<usize> {
        let text = self.text();
        text.grapheme_indices(true)
            .map(|(i, _)| i)
            .chain([text.len()])
            .collect()
    }

    fn split(&self, at: usize, new_node: NodeId) -> Result<[Self; 2], EditError> {
        let bounds = self.bounds();
        let at = *bounds.get(at).ok_or(EditError::OutOfRange {
            start: at,
            end: at,
            len: bounds.len() - 1,
        })?;
        // Hidden content at the split stays before it, except at the very start.
        let mut cut = None;
        let (mut pos, mut depth) = (0, 0usize);
        for (i, inline) in self.inlines.iter().enumerate() {
            let inside = pos < at && at < pos + inline.len();
            if depth == 0 && (inside || pos == at && (at > 0 || cut.is_none())) {
                cut = Some((i, at - pos));
            }
            match inline {
                Inline::Opaque {
                    kind: OpaqueKind::Open,
                    ..
                } => depth += 1,
                Inline::Opaque {
                    kind: OpaqueKind::Close,
                    ..
                } => depth = depth.saturating_sub(1),
                _ => {}
            }
            pos += inline.len();
        }
        if depth == 0 && pos == at && (at > 0 || cut.is_none()) {
            cut = Some((self.inlines.len(), 0));
        }
        let (i, offset) = cut.ok_or(EditError::SplitInside)?;

        let mut left = self.inlines[..i].to_vec();
        let mut right = self.inlines[i..].to_vec();
        if offset > 0
            && let Some(Inline::Text { text, format }) = right.first_mut()
        {
            let rest = text.split_off(offset);
            left.push(Inline::Text {
                text: std::mem::replace(text, rest),
                format: format.clone(),
            });
        }
        // An empty half remembers the format, so that typing there looks like the text around it.
        let format = |inline: &Inline| match inline {
            Inline::Text { format, .. } => Some(Inline::Text {
                text: String::new(),
                format: format.clone(),
            }),
            Inline::Opaque { .. } => None,
        };
        let (last, first) = (
            left.iter().rev().find_map(format),
            right.iter().find_map(format),
        );
        match (last, first) {
            (Some(last), None) => right.push(last),
            (None, Some(first)) => left.push(first),
            _ => {}
        }
        Ok([
            Self {
                inlines: left,
                ends_section: false,
                ..self.clone()
            },
            Self {
                id: new_node,
                inlines: right,
                ..self.clone()
            },
        ])
    }

    fn merged(&self, next: &Self) -> Result<Self, EditError> {
        if self.parent != next.parent || self.ends_section {
            return Err(EditError::Separated);
        }
        let inlines = |own: &[Inline]| [own, &next.inlines].concat();
        if self.text().is_empty() {
            // Removing an empty line must not restyle the text after it.
            let mut own = self.inlines.clone();
            own.retain(|i| matches!(i, Inline::Opaque { .. }));
            return Ok(Self {
                inlines: inlines(&own),
                ..next.clone()
            });
        }
        if next.ends_section && self.source != next.source {
            return Err(EditError::Separated);
        }
        Ok(Self {
            inlines: inlines(&self.inlines),
            ends_section: next.ends_section,
            ..self.clone()
        })
    }

    fn byte_range(&self, range: Range<usize>) -> Result<Range<usize>, EditError> {
        let bounds = self.bounds();
        if range.start > range.end || range.end >= bounds.len() {
            return Err(EditError::OutOfRange {
                start: range.start,
                end: range.end,
                len: bounds.len() - 1,
            });
        }
        Ok(bounds[range.start]..bounds[range.end])
    }

    /// The content after setting format values on a range of grapheme clusters.
    pub fn formatted(
        &self,
        range: Range<usize>,
        changes: CharFormat,
    ) -> Result<Vec<Inline>, EditError> {
        let range = self.byte_range(range)?;
        let mut out = Vec::with_capacity(self.inlines.len() + 2);
        let mut end = 0;
        for inline in &self.inlines {
            let start = end;
            end += inline.len();
            let Inline::Text { text, format } = inline else {
                out.push(inline.clone());
                continue;
            };
            let from = range.start.clamp(start, end) - start;
            let to = range.end.clamp(start, end) - start;
            if from == to {
                out.push(inline.clone());
                continue;
            }
            let changed = RunFormat {
                source: format.source.clone(),
                changes: format.changes.clone().with(changes.clone()),
            };
            for (part, format) in [
                (&text[..from], format),
                (&text[from..to], &changed),
                (&text[to..], format),
            ] {
                if !part.is_empty() {
                    out.push(Inline::Text {
                        text: part.to_owned(),
                        format: format.clone(),
                    });
                }
            }
        }
        Ok(out)
    }

    /// The content after replacing a range of grapheme clusters.
    pub fn replaced(&self, range: Range<usize>, new: &str) -> Result<Vec<Inline>, EditError> {
        let Range { start, end } = self.byte_range(range)?;

        let mut spans = Vec::with_capacity(self.inlines.len());
        let mut pos = 0;
        for inline in &self.inlines {
            spans.push(pos..pos + inline.len());
            pos += inline.len();
        }
        // Replacement keeps the format of the first replaced run; insertion extends the run before it.
        let hosts = |test: &dyn Fn(&Range<usize>) -> bool| {
            self.inlines
                .iter()
                .zip(&spans)
                .position(|(inline, span)| matches!(inline, Inline::Text { .. }) && test(span))
        };
        let at_start = |s: &Range<usize>| s.start <= start && start < s.end;
        let replaced = if start < end { hosts(&at_start) } else { None };
        let host = replaced
            .or_else(|| hosts(&|s| s.start < start && start <= s.end))
            .or_else(|| hosts(&at_start))
            .or_else(|| hosts(&|s| s.start == start));

        let mut out = Vec::with_capacity(self.inlines.len() + 1);
        let mut pending = host.is_none() && !new.is_empty();
        let unformatted = || Inline::Text {
            text: new.to_owned(),
            format: RunFormat::default(),
        };
        for (i, (inline, span)) in self.inlines.iter().zip(&spans).enumerate() {
            if pending && span.start >= start {
                out.push(unformatted());
                pending = false;
            }
            match inline {
                Inline::Text { text, format } => {
                    let left = &text[..start.clamp(span.start, span.end) - span.start];
                    let right = &text[end.clamp(span.start, span.end) - span.start..];
                    let middle = if host == Some(i) { new } else { "" };
                    let text = [left, middle, right].concat();
                    if !text.is_empty() {
                        out.push(Inline::Text {
                            text,
                            format: format.clone(),
                        });
                    }
                }
                Inline::Opaque { kind, .. } => {
                    let selected = start < span.end && span.start < end;
                    if *kind != OpaqueKind::Object || !selected {
                        out.push(inline.clone());
                    }
                }
            }
        }
        if pending {
            out.push(unformatted());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str, format: usize) -> Inline {
        Inline::Text {
            text: s.into(),
            format: RunFormat {
                source: Some(format..format + 1),
                ..RunFormat::default()
            },
        }
    }

    fn doc(inlines: Vec<Inline>) -> Document {
        let p = Paragraph {
            id: NodeId(1),
            style: None,
            inlines,
            source: 0..0,
            parent: 0,
            ends_section: false,
            format: ParagraphFormat::default(),
        };
        Document {
            version: 0,
            blocks: vec![Arc::new(Block::Paragraph(p))],
            styles: Arc::default(),
        }
    }

    fn replace(range: Range<usize>, text: &str) -> Op {
        Op::ReplaceText {
            node: NodeId(1),
            range,
            text: text.into(),
        }
    }

    #[test]
    fn replacement_across_runs_keeps_first_format() {
        let mut d = doc(vec![text("가나", 0), text("다라", 5)]);
        let before = d.clone();
        let undo = d.apply(replace(1..3, "X")).unwrap();
        assert_eq!(
            d.paragraph(NodeId(1)).unwrap().inlines,
            [text("가X", 0), text("라", 5)]
        );
        d.apply(undo).unwrap();
        assert_eq!(d, before);
    }

    #[test]
    fn insertion_at_run_boundary_extends_previous_run() {
        let mut d = doc(vec![text("a", 0), text("b", 5)]);
        d.apply(replace(1..1, "x")).unwrap();
        assert_eq!(
            d.paragraph(NodeId(1)).unwrap().inlines,
            [text("ax", 0), text("b", 5)]
        );
    }

    #[test]
    fn insertion_into_empty_paragraph() {
        let mut d = doc(vec![]);
        d.apply(replace(0..0, "x")).unwrap();
        assert_eq!(d.paragraph(NodeId(1)).unwrap().text(), "x");
    }

    #[test]
    fn only_selected_objects_are_deleted() {
        let image = Inline::Opaque {
            source: 9..10,
            kind: OpaqueKind::Object,
        };
        let bookmark = Inline::Opaque {
            source: 7..8,
            kind: OpaqueKind::Hidden,
        };
        let c = text("c", 5);
        let mut d = doc(vec![
            text("ab", 0),
            bookmark.clone(),
            c.clone(),
            image.clone(),
        ]);
        let before = d.clone();
        for (range, new, left) in [
            (0..3, "", vec![bookmark.clone(), image]),
            (2..4, "", vec![text("ab", 0), bookmark.clone()]),
            // Text in place of an object looks like the text before it.
            (3..4, "x", vec![text("ab", 0), bookmark, text("cx", 5)]),
        ] {
            let undo = d.apply(replace(range, new)).unwrap();
            assert_eq!(d.paragraphs()[0].inlines, left);
            d.apply(undo).unwrap();
            assert_eq!(d, before);
        }
    }

    #[test]
    fn split_and_merge_undo_exactly() {
        let mark = |at: usize, kind| Inline::Opaque {
            source: at..at + 1,
            kind,
        };
        let link = [
            mark(7, OpaqueKind::Open),
            text("cd", 5),
            mark(9, OpaqueKind::Close),
        ];
        let mut d = doc([vec![text("ab", 0)], link.to_vec()].concat());
        let before = d.clone();
        let split = |at| Op::SplitParagraph {
            node: NodeId(1),
            at,
            new_node: NodeId(2),
        };
        assert_eq!(d.apply(split(3)), Err(EditError::SplitInside));
        for at in [0, 1, 2, 4] {
            let undo = d.apply(split(at)).unwrap();
            assert_eq!(d.paragraphs()[0].text(), "abcd"[..at]);
            assert_eq!(d.paragraphs()[1].text(), "abcd"[at..]);
            let merge = Op::MergeParagraphs {
                node: NodeId(1),
                next: NodeId(2),
            };
            let split_again = d.apply(merge).unwrap();
            assert_eq!(d.paragraphs()[0].text(), "abcd");
            d.apply(split_again).unwrap();
            d.apply(undo).unwrap();
            assert_eq!(d, before);
        }

        // Typing in the new empty paragraph continues the format of the text before it.
        d.apply(split(4)).unwrap();
        d.apply(Op::ReplaceText {
            node: NodeId(2),
            range: 0..0,
            text: "x".into(),
        })
        .unwrap();
        assert_eq!(d.paragraphs()[1].inlines, [text("x", 5)]);
    }

    #[test]
    fn formatting_splits_runs_and_undoes_exactly() {
        let bold = CharFormat {
            bold: Some(true),
            ..CharFormat::default()
        };
        let image = Inline::Opaque {
            source: 9..10,
            kind: OpaqueKind::Object,
        };
        let mut d = doc(vec![text("가나", 0), image.clone(), text("다", 5)]);
        let before = d.clone();
        let undo = d
            .apply(Op::Format {
                node: NodeId(1),
                range: 1..4,
                changes: bold.clone(),
            })
            .unwrap();
        let bolded = |s: &str, at: usize| Inline::Text {
            text: s.into(),
            format: RunFormat {
                source: Some(at..at + 1),
                changes: bold.clone(),
            },
        };
        assert_eq!(
            d.paragraphs()[0].inlines,
            [text("가", 0), bolded("나", 0), image, bolded("다", 5)]
        );
        d.apply(undo).unwrap();
        assert_eq!(d, before);
    }

    #[test]
    fn offsets_count_grapheme_clusters() {
        let mut d = doc(vec![text("e\u{301}한", 0)]);
        d.apply(replace(0..1, "")).unwrap();
        assert_eq!(d.paragraph(NodeId(1)).unwrap().text(), "한");
        assert!(matches!(
            d.apply(replace(0..2, "")),
            Err(EditError::OutOfRange { len: 1, .. })
        ));
    }
}
