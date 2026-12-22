//! Divides a document into pages.

use std::{collections::HashMap, sync::Arc};

use model::{Block, Document, NodeId, Section, Styles, Table};

use crate::{Line, TWIP, fonts::Fonts, paragraph};

/// Room between the sides of a cell and its text, which Word uses when the file says nothing.
// shortcut: cell margins, row heights and borders of the document are not read, use them when table styles are
const CELL_MARGIN: i32 = 108 * TWIP;
const BORDER: i32 = 50;
/// Cells meet in the middle of the border between them, as in LibreOffice.
const HALF: i32 = BORDER / 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Page {
    pub width: i32,
    pub height: i32,
    pub items: Vec<Item>,
}

/// Something to draw, placed from the top left corner of the page.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Item {
    Line {
        node: NodeId,
        x: i32,
        y: i32,
        line: Arc<Line>,
    },
    /// A filled rectangle.
    Rule {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        /// 0xRRGGBB
        color: u32,
    },
    /// Lines placed from the corner of a box that cuts them off.
    Box {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        lines: Vec<(i32, i32, Line)>,
    },
}

impl Item {
    fn moved(mut self, dx: i32, dy: i32) -> Self {
        let (Self::Line { x, y, .. } | Self::Rule { x, y, .. } | Self::Box { x, y, .. }) =
            &mut self;
        *x = x.saturating_add(dx);
        *y = y.saturating_add(dy);
        self
    }
}

/// A part that is never divided between pages.
#[derive(Clone)]
struct Piece {
    before: i32,
    height: i32,
    /// Part of the height that may hang over the end of a page.
    spare: i32,
    after: i32,
    items: Vec<Item>,
    /// Stays on one page with the piece after it.
    with_next: bool,
    ends_page: bool,
}

#[derive(Clone)]
struct CellBox {
    x: i32,
    width: i32,
    pieces: Vec<Piece>,
    /// Whether the cell is closed above and below.
    top: bool,
    bottom: bool,
}

struct RowBox {
    cells: Vec<CellBox>,
    is_header: bool,
    keep_whole: bool,
}

struct Cached {
    block: Arc<Block>,
    lines: Vec<Arc<Line>>,
    round: u64,
}

/// Lines of the paragraphs laid out last, so that an edit breaks only what it changed.
/// Belongs to one document and one set of fonts.
#[derive(Default)]
pub struct Cache {
    styles: Arc<Styles>,
    /// By paragraph and the width it was given.
    paragraphs: HashMap<(NodeId, i32), Cached>,
    round: u64,
}

impl Cache {
    fn start(&mut self, styles: &Arc<Styles>) {
        // Equal pointers are compared first, so this is cheap while the styles stay.
        if self.styles != *styles {
            self.paragraphs.clear();
            self.styles = styles.clone();
        }
        self.round += 1;
    }

    /// Forgets paragraphs that are gone.
    fn finish(&mut self) {
        let round = self.round;
        self.paragraphs.retain(|_, cached| cached.round == round);
    }

    /// `block` has to be a paragraph.
    fn lines(&mut self, block: &Arc<Block>, width: i32, fonts: &mut Fonts) -> Vec<Arc<Line>> {
        let Block::Paragraph(p) = &**block else {
            return Vec::new();
        };
        if let Some(cached) = self.paragraphs.get_mut(&(p.id, width))
            && cached.block == *block
        {
            cached.round = self.round;
            return cached.lines.clone();
        }
        let lines = paragraph(p, &self.styles, width, fonts);
        let lines: Vec<_> = lines.into_iter().map(Arc::new).collect();
        let cached = Cached {
            block: block.clone(),
            lines: lines.clone(),
            round: self.round,
        };
        self.paragraphs.insert((p.id, width), cached);
        lines
    }
}

// shortcut: all pages are filled again after an edit, stop at the first unchanged page when that is too slow
pub fn pages(document: &Document, fonts: &mut Fonts, cache: &mut Cache) -> Vec<Page> {
    let styles = &document.styles;
    cache.start(styles);
    let mut flow = Flow::new(styles.last_section);
    let mut is_first = true;
    let ends_section = |b: &Arc<Block>| matches!(&**b, Block::Paragraph(p) if p.ends_section);
    for blocks in document.blocks.split_inclusive(ends_section) {
        let section = match blocks.last().map(|b| &**b) {
            Some(Block::Paragraph(p)) if p.ends_section => styles.sections.get(&p.source.start),
            _ => None,
        };
        let section = *section.unwrap_or(&styles.last_section);
        if is_first {
            flow = Flow::new(section);
            is_first = false;
        } else {
            flow.enter(section);
        }
        let width = flow.text_width();
        for block in blocks {
            match &**block {
                Block::Paragraph(_) => {
                    let block = std::slice::from_ref(block);
                    flow.place(pieces(block, styles, width, fonts, cache));
                }
                Block::Table(t) => flow.table(rows(t, styles, width, fonts, cache)),
            }
        }
    }
    cache.finish();
    flow.pages
}

/// Lays out blocks below each other, starting at the left edge.
fn pieces(
    blocks: &[Arc<Block>],
    styles: &Styles,
    width: i32,
    fonts: &mut Fonts,
    cache: &mut Cache,
) -> Vec<Piece> {
    let mut out = Vec::new();
    for block in blocks {
        let p = match &**block {
            Block::Paragraph(p) => p,
            Block::Table(t) => {
                // shortcut: rows of a table inside a cell are not split, split them when a document shows it
                let rows = rows(t, styles, width, fonts, cache);
                let count = rows.len();
                for (i, row) in rows.into_iter().enumerate() {
                    let (items, height, _) = fill(row.cells, i32::MAX, true);
                    out.push(Piece {
                        before: if i == 0 { HALF } else { 0 },
                        height,
                        spare: 0,
                        after: if i + 1 == count { HALF } else { 0 },
                        items,
                        with_next: false,
                        ends_page: false,
                    });
                }
                continue;
            }
        };
        let format = styles.layout(p);
        let space = |v: Option<u32>| v.unwrap_or(0) as i32 * TWIP;
        let lines = cache.lines(block, width, fonts);
        let count = lines.len();
        for (i, line) in lines.into_iter().enumerate() {
            out.push(Piece {
                before: if i == 0 {
                    space(format.space_before)
                } else {
                    0
                },
                height: line.height,
                spare: line.spare,
                after: if i + 1 == count {
                    space(format.space_after)
                } else {
                    0
                },
                // Word leaves no first or last line of a paragraph alone on a page.
                // shortcut: `widowControl`, `keepNext`, `keepLines` and `pageBreakBefore` are not read, use them when a document shows it
                with_next: !line.ends_page && i + 1 < count && (i == 0 || i + 2 == count),
                ends_page: line.ends_page,
                items: vec![Item::Line {
                    node: p.id,
                    x: 0,
                    y: 0,
                    line,
                }],
            });
        }
    }
    out
}

/// Widths of all grid columns. Those the file does not give share the room that is left.
fn columns(t: &Table, width: i32) -> Vec<i32> {
    let used = t.rows.iter().map(|r| r.cells.iter().map(|c| c.span).sum());
    let count = used.max().unwrap_or(0).max(t.columns.len());
    let mut columns: Vec<i32> = t.columns.iter().map(|c| *c as i32 * TWIP).collect();
    columns.resize(count, 0);
    let unknown = columns.iter().filter(|c| **c == 0).count() as i32;
    let given = columns.iter().fold(0i32, |a, c| a.saturating_add(*c));
    for column in columns.iter_mut().filter(|c| **c == 0) {
        *column = width.saturating_sub(given).max(0) / unknown;
    }
    columns
}

fn rows(
    t: &Table,
    styles: &Styles,
    width: i32,
    fonts: &mut Fonts,
    cache: &mut Cache,
) -> Vec<RowBox> {
    let columns = columns(t, width);
    let sum = |widths: &[i32]| widths.iter().fold(0i32, |a, w| a.saturating_add(*w));
    // Grid columns in which a row goes on with a cell from above.
    let continued = |row: usize| -> Vec<usize> {
        let mut at = 0;
        let mut out = Vec::new();
        for cell in t.rows.get(row).map_or(&[][..], |r| &r.cells) {
            if cell.continues {
                out.push(at);
            }
            at += cell.span;
        }
        out
    };
    let mut out = Vec::new();
    for (i, row) in t.rows.iter().enumerate() {
        let below = continued(i + 1);
        let mut at = 0;
        let mut cells = Vec::new();
        for cell in &row.cells {
            let width = sum(&columns[at..at + cell.span]);
            // Text of a merged cell is in its first row, which grows to hold it.
            // shortcut: Word spreads that height over the merged rows, do so when a document shows it
            let blocks = if cell.continues {
                &[]
            } else {
                &cell.blocks[..]
            };
            cells.push(CellBox {
                x: sum(&columns[..at]),
                width,
                pieces: pieces(
                    blocks,
                    styles,
                    (width - 2 * CELL_MARGIN).max(0),
                    fonts,
                    cache,
                ),
                top: !cell.continues || i == 0,
                bottom: !below.contains(&at),
            });
            at += cell.span;
        }
        out.push(RowBox {
            cells,
            is_header: row.is_header,
            keep_whole: row.keep_whole,
        });
    }
    out
}

/// How many pieces of a cell fit into `room`, and the height they take with half of its top border.
fn fitting(pieces: &[Piece], room: i32, force: bool) -> (usize, i32) {
    let mut height = HALF;
    for (i, piece) in pieces.iter().enumerate() {
        let end = height
            .saturating_add(piece.before)
            .saturating_add(piece.height);
        let below = end.saturating_add(piece.after);
        // The last piece goes on if the space below it does not fit, but a single one may stay.
        let is_last = i > 0 && i + 1 == pieces.len();
        let needed = if is_last { below } else { end };
        if needed.saturating_sub(piece.spare) > room && !(force && i == 0) {
            return (i, height);
        }
        height = below.min(room.max(end.saturating_sub(piece.spare)));
    }
    (pieces.len(), height)
}

/// Draws as much of a row as fits. Returns the items, their height and what is left of the cells.
/// With `force`, every cell gets at least one piece.
fn fill(cells: Vec<CellBox>, room: i32, force: bool) -> (Vec<Item>, i32, Option<Vec<CellBox>>) {
    let fits: Vec<_> = cells
        .iter()
        .map(|c| fitting(&c.pieces, room, force))
        .collect();
    let height = fits.iter().map(|(_, height)| *height).max().unwrap_or(0);
    let is_split = cells.iter().zip(&fits).any(|(c, f)| f.0 < c.pieces.len());
    let mut items = Vec::new();
    let mut left = Vec::new();
    for (mut cell, (count, _)) in cells.into_iter().zip(fits) {
        let rest = cell.pieces.split_off(count);
        let mut y = HALF;
        for piece in cell.pieces {
            y = y.saturating_add(piece.before);
            let moved = piece.items.into_iter();
            items.extend(moved.map(|item| item.moved(cell.x + CELL_MARGIN, y)));
            y = y.saturating_add(piece.height).saturating_add(piece.after);
        }
        let mut rule = |x, y, width, height| {
            items.push(Item::Rule {
                x,
                y,
                width,
                height,
                color: 0,
            });
        };
        rule(cell.x - HALF, 0, BORDER, height);
        rule(cell.x + cell.width - HALF, 0, BORDER, height);
        if cell.top {
            rule(cell.x - HALF, -HALF, cell.width + BORDER, BORDER);
        }
        if cell.bottom || is_split {
            rule(cell.x - HALF, height - HALF, cell.width + BORDER, BORDER);
        }
        left.push(CellBox {
            pieces: rest,
            top: true,
            ..cell
        });
    }
    (items, height, is_split.then_some(left))
}

struct Flow {
    pages: Vec<Page>,
    section: Section,
    y: i32,
    /// Where the content of the page starts, below repeated header rows.
    start: i32,
    /// The next piece goes on a new page.
    is_ended: bool,
    /// The page was started because the one before was full.
    is_overflow: bool,
}

impl Flow {
    fn new(section: Section) -> Self {
        let mut flow = Self {
            pages: Vec::new(),
            section,
            y: 0,
            start: 0,
            is_ended: false,
            is_overflow: false,
        };
        flow.new_page(false);
        flow
    }

    fn new_page(&mut self, is_overflow: bool) {
        self.pages.push(Page {
            width: self.section.width as i32 * TWIP,
            height: self.section.height as i32 * TWIP,
            items: Vec::new(),
        });
        self.y = self.section.top as i32 * TWIP;
        self.start = self.y;
        self.is_ended = false;
        self.is_overflow = is_overflow;
    }

    fn enter(&mut self, section: Section) {
        let size = |s: &Section| (s.width, s.height);
        let goes_on = section.continuous && size(&section) == size(&self.section);
        self.section = section;
        if !goes_on {
            self.new_page(false);
        }
    }

    fn text_width(&self) -> i32 {
        let s = &self.section;
        (s.width as i32 - s.left as i32 - s.right as i32).max(0) * TWIP
    }

    fn bottom(&self) -> i32 {
        (self.section.height as i32 - self.section.bottom as i32) * TWIP
    }

    fn at_top(&self) -> bool {
        self.y == self.start
    }

    fn draw(&mut self, items: Vec<Item>) {
        let (x, y) = (self.section.left as i32 * TWIP, self.y);
        if let Some(page) = self.pages.last_mut() {
            page.items
                .extend(items.into_iter().map(|item| item.moved(x, y)));
        }
    }

    fn place(&mut self, pieces: Vec<Piece>) {
        let mut is_kept = false;
        for i in 0..pieces.len() {
            if self.is_ended {
                self.new_page(false);
            }
            // Pieces that stay together move on together, unless even a whole page is too small.
            let mut end = i;
            while !is_kept && pieces[end].with_next && end + 1 < pieces.len() {
                end += 1;
            }
            let height = |pieces: &[Piece]| {
                let all = pieces.iter().fold(0i32, |a, p| {
                    a.saturating_add(p.before).saturating_add(p.height)
                });
                all.saturating_sub(pieces.last().map_or(0, |p| p.spare))
            };
            let room = self.bottom() - self.y;
            let page = self.bottom() - self.section.top as i32 * TWIP;
            let group = height(&pieces[i..=end]);
            let needed = if group <= page {
                group
            } else {
                height(&pieces[i..=i])
            };
            if needed > room && !self.at_top() {
                self.new_page(true);
            }
            is_kept = pieces[i].with_next;

            let piece = &pieces[i];
            // Word drops the space above a paragraph that moved to a new page.
            if !(self.at_top() && self.is_overflow) {
                self.y = self.y.saturating_add(piece.before);
            }
            self.draw(piece.items.clone());
            self.y = self
                .y
                .saturating_add(piece.height)
                .saturating_add(piece.after);
            self.is_ended = piece.ends_page;
        }
    }

    fn table(&mut self, rows: Vec<RowBox>) {
        if self.is_ended {
            self.new_page(false);
        }
        self.open_table();
        let count = rows.iter().take_while(|r| r.is_header).count();
        let mut header = Vec::new();
        let mut header_height = 0i32;
        for row in &rows[..count] {
            let (items, height, _) = fill(row.cells.clone(), i32::MAX, true);
            header.extend(items.into_iter().map(|i| i.moved(0, header_height)));
            header_height = header_height.saturating_add(height);
        }
        // Header rows that leave no room for others are not repeated.
        let page = self.bottom() - self.section.top as i32 * TWIP;
        if header_height > page / 2 {
            header.clear();
        }
        for (i, row) in rows.into_iter().enumerate() {
            let header = if i < count { &[][..] } else { &header };
            let mut cells = row.cells;
            loop {
                let room = self.bottom() - self.y;
                let fits = |c: &CellBox| fitting(&c.pieces, room, false).0;
                let is_whole = |c: &CellBox| fitting(&c.pieces, i32::MAX, false).1 <= room;
                let is_whole = cells.iter().all(is_whole);
                // Nothing may stay, or nothing would go on.
                let is_stuck = cells.iter().any(|c| !c.pieces.is_empty() && fits(c) == 0)
                    || cells.iter().all(|c| fits(c) == c.pieces.len());
                if !is_whole && (row.keep_whole || is_stuck) && !self.at_top() {
                    self.next_table_page(header, header_height);
                    continue;
                }
                let (items, height, left) = fill(cells, room, self.at_top());
                self.draw(items);
                self.y = self.y.saturating_add(height);
                match left {
                    Some(left) => cells = left,
                    None => break,
                }
                self.next_table_page(header, header_height);
            }
        }
        self.y = self.y.saturating_add(HALF);
    }

    /// Leaves room for the upper half of the first border.
    fn open_table(&mut self) {
        if self.at_top() {
            self.start += HALF;
        }
        self.y = self.y.saturating_add(HALF);
    }

    fn next_table_page(&mut self, header: &[Item], height: i32) {
        self.new_page(true);
        self.open_table();
        if !header.is_empty() {
            self.draw(header.to_vec());
            self.y = self.y.saturating_add(height);
            self.start = self.y;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{
        Cell, Inline, LineSpacing, OpaqueKind, Paragraph, ParagraphFormat, Row, RunFormat,
    };

    fn text(id: u64, text: &str) -> Paragraph {
        Paragraph {
            id: NodeId(id),
            style: None,
            inlines: vec![Inline::Text {
                text: text.into(),
                format: RunFormat::default(),
            }],
            source: id as usize..id as usize,
            parent: 0,
            ends_section: false,
            format: ParagraphFormat::default(),
        }
    }

    /// Room for four lines of 10 pt text, which are 1300 high without a font, and three borders.
    fn section() -> Section {
        Section {
            width: 4000,
            height: 1270,
            top: 100,
            bottom: 100,
            left: 200,
            right: 200,
            continuous: false,
        }
    }

    /// Node and distance from the top of each line, by page.
    fn lines(blocks: Vec<Block>, styles: Styles) -> Vec<Vec<(u64, i32)>> {
        let document = Document {
            version: 0,
            blocks: blocks.into_iter().map(Arc::new).collect(),
            styles: Arc::new(Styles {
                last_section: section(),
                ..styles
            }),
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let line = |item: &Item| match item {
            Item::Line { node, y, .. } => Some((node.0, *y)),
            _ => None,
        };
        pages(&document, &mut fonts, &mut Cache::default())
            .iter()
            .map(|page| page.items.iter().filter_map(line).collect())
            .collect()
    }

    fn nodes(pages: &[Vec<(u64, i32)>]) -> Vec<Vec<u64>> {
        let page = |p: &Vec<(u64, i32)>| p.iter().map(|(node, _)| *node).collect();
        pages.iter().map(page).collect()
    }

    #[test]
    fn full_pages_go_on_without_single_lines() {
        let block = |id, s: &str| Block::Paragraph(text(id, s));
        let all = |blocks| nodes(&lines(blocks, Styles::default()));
        assert_eq!(all(vec![]), [[0u64; 0]]);
        assert_eq!(
            all(vec![block(1, "a\na\na\na\na\na")]),
            [vec![1; 4], vec![1; 2]]
        );
        // One line alone may not stay behind, nor go on.
        assert_eq!(
            all(vec![block(1, "a\na\na"), block(2, "b\nb")]),
            [vec![1; 3], vec![2; 2]]
        );
        assert_eq!(
            all(vec![block(1, "a\na\na\na\na")]),
            [vec![1; 3], vec![1; 2]]
        );
        // Space above is dropped only on a page that follows a full one.
        let mut spaced = text(2, "b");
        spaced.format.space_before = Some(100);
        let blocks = vec![
            Block::Paragraph(Paragraph {
                id: NodeId(1),
                ..spaced.clone()
            }),
            block(3, "c\nc"),
            Block::Paragraph(spaced),
        ];
        let pages = lines(blocks, Styles::default());
        assert_eq!(pages[0][0], (1, 1000));
        assert_eq!(pages[1], [(2, 500)]);
        // Room that line spacing adds below the last line may hang over the end.
        let mut multiple = text(1, "a\na\na\na");
        multiple.format.line_spacing = Some(LineSpacing::Multiple(250));
        assert_eq!(all(vec![Block::Paragraph(multiple)]), [vec![1; 4]]);
    }

    #[test]
    fn only_changed_paragraphs_are_broken_again() {
        let block = |id, s: &str| Arc::new(Block::Paragraph(text(id, s)));
        let mut document = Document {
            version: 0,
            blocks: vec![block(1, "a"), block(2, "b"), block(3, "c")],
            styles: Arc::new(Styles {
                last_section: section(),
                ..Styles::default()
            }),
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let mut cache = Cache::default();
        let line = |pages: &[Page], node| {
            let mut items = pages.iter().flat_map(|p| &p.items);
            items.find_map(|item| match item {
                Item::Line { node: n, line, .. } if n.0 == node => Some(line.clone()),
                _ => None,
            })
        };
        let before = pages(&document, &mut fonts, &mut cache);
        document.blocks[1] = block(2, "b\nb\nb\nb");
        document.blocks.remove(0);
        let after = pages(&document, &mut fonts, &mut cache);
        assert_eq!(after, pages(&document, &mut fonts, &mut Cache::default()));
        let is_same =
            |node| Arc::ptr_eq(&line(&before, node).unwrap(), &line(&after, node).unwrap());
        assert!(is_same(3));
        assert!(!is_same(2));
        assert_eq!(cache.paragraphs.len(), 2);

        // Other styles may change any paragraph.
        let mut styles = (*document.styles).clone();
        styles.default.half_points = Some(40);
        document.styles = Arc::new(styles);
        let larger = pages(&document, &mut fonts, &mut cache);
        assert_eq!(line(&larger, 3).unwrap().height, 2600);
    }

    #[test]
    fn breaks_and_sections_start_pages() {
        let page_break = Inline::Opaque {
            source: 70..71,
            kind: OpaqueKind::Object,
        };
        let mut first = text(1, "a");
        first.inlines.push(page_break);
        let mut second = text(2, "b");
        second.ends_section = true;
        let mut third = text(3, "c");
        third.ends_section = true;
        let styles = Styles {
            page_breaks: [70].into(),
            sections: [
                (2, section()),
                (
                    3,
                    Section {
                        continuous: true,
                        ..section()
                    },
                ),
            ]
            .into(),
            ..Styles::default()
        };
        let blocks = [first, second, third, text(4, "d")].map(Block::Paragraph);
        assert_eq!(
            nodes(&lines(blocks.to_vec(), styles)),
            [vec![1], vec![2, 3], vec![4]]
        );
    }

    #[test]
    fn tables_split_and_repeat_their_header() {
        let row = |texts: &[(u64, &str)]| Row {
            cells: texts
                .iter()
                .map(|(id, s)| Cell {
                    blocks: vec![Arc::new(Block::Paragraph(text(*id, s)))],
                    span: 1,
                    continues: false,
                })
                .collect(),
            ..Row::default()
        };
        let table = |keep_whole| {
            Block::Table(Table {
                id: NodeId(9),
                columns: vec![1000, 0],
                rows: vec![
                    Row {
                        is_header: true,
                        ..row(&[(1, "h")])
                    },
                    row(&[(2, "a")]),
                    Row {
                        keep_whole,
                        ..row(&[(3, "b\nb\nb"), (4, "c")])
                    },
                ],
            })
        };
        let all = |keep_whole| nodes(&lines(vec![table(keep_whole)], Styles::default()));
        assert_eq!(all(false), [vec![1, 2, 3, 3, 4], vec![1, 3]]);
        assert_eq!(all(true), [vec![1, 2], vec![1, 3, 3, 3, 4]]);

        // Space below that does not fit moves the last line of a cell, but not its only one.
        let spaced = |texts: &[(u64, &str)]| {
            let mut row = row(texts);
            for cell in &mut row.cells {
                for block in &mut cell.blocks {
                    if let Block::Paragraph(p) = Arc::make_mut(block) {
                        p.format.space_after = Some(100);
                    }
                }
            }
            row
        };
        let split = |rows| {
            let table = Table {
                id: NodeId(9),
                columns: vec![1000, 0],
                rows,
            };
            nodes(&lines(vec![Block::Table(table)], Styles::default()))
        };
        assert_eq!(
            split(vec![row(&[(1, "a\na")]), spaced(&[(2, "b"), (3, "c\nc")])]),
            [vec![1, 1, 2, 3], vec![3]]
        );
        assert_eq!(
            split(vec![row(&[(1, "a\na\na")]), spaced(&[(2, "b")])]),
            [vec![1, 1, 1], vec![2]]
        );

        let Block::Table(mut table) = table(false) else {
            unreachable!();
        };
        assert_eq!(columns(&table, 18000), [5000, 13000]);
        // A row higher than any page is split even if it should not be.
        table.rows = vec![Row {
            keep_whole: true,
            ..row(&[(1, "a\na\na\na\na")])
        }];
        let pages = lines(vec![Block::Table(table)], Styles::default());
        assert_eq!(nodes(&pages), [vec![1; 4], vec![1]]);
    }
}
