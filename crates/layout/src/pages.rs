//! Divides a document into pages.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use model::{
    Block, Border, CellAlign, Document, Field, Image, Inline, Label, NodeId, NumberStyle,
    OpaqueKind, Origin, Paragraph, Profile, Section, Spot, Styles, Table, Wrap,
};

use crate::{Area, Line, Numbers, TWIP, equation, fonts::Fonts, length, paragraph};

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
    /// A picture or shape that floats.
    Picture {
        x: i32,
        y: i32,
        image: Arc<Image>,
        /// Text of a shape, from its top left corner.
        text: Vec<Item>,
    },
}

impl Item {
    fn moved(mut self, dx: i32, dy: i32) -> Self {
        let (Self::Line { x, y, .. }
        | Self::Rule { x, y, .. }
        | Self::Box { x, y, .. }
        | Self::Picture { x, y, .. }) = &mut self;
        *x = x.saturating_add(dx);
        *y = y.saturating_add(dy);
        self
    }

    /// Moves a picture that is placed on the page rather than next to its paragraph.
    fn settled(mut self, section: &Section) -> Self {
        if let Self::Picture { x, y, image, .. } = &mut self
            && let Some(float) = image.float
        {
            let s = section;
            let sides = [
                (x, float.x, image.width, s.width, s.left, s.right),
                (y, float.y, image.height, s.height, s.top, s.bottom),
            ];
            for (at, (origin, spot), size, whole, before, after) in sides {
                let [whole, before, after] = [whole, before, after].map(|v| v as i32 * TWIP);
                *at = match origin {
                    Origin::Paragraph => continue,
                    Origin::Page => place(spot, 0, whole, length(size)),
                    Origin::Margins => place(spot, before, whole - before - after, length(size)),
                };
            }
        }
        self
    }

    /// The room that text next to a picture keeps free.
    fn areas(&self) -> Vec<Area> {
        let Self::Picture { x, y, image, .. } = self else {
            return Vec::new();
        };
        let (sides, widest) = match image.float.map(|f| f.wrap) {
            Some(Wrap::Around(sides)) => (sides, false),
            Some(Wrap::AroundWidest(sides)) => (sides, true),
            Some(Wrap::InFront | Wrap::Behind | Wrap::Below(..)) | None => return Vec::new(),
        };
        let [above, right, below, left] = sides.map(length);
        let (width, height) = (length(image.width), length(image.height));
        let area = |from: i32, to: i32, top: i32, bottom: i32| Area {
            left: x.saturating_add(from - left),
            right: x.saturating_add(to + right),
            top: y.saturating_add(top),
            bottom: y.saturating_add(bottom),
            widest,
        };
        if image.contour.is_empty() {
            return vec![area(0, width, -above, height + below)];
        }
        let scaled = |size: i32, v: i32| (i64::from(size) * i64::from(v) / 21600) as i32;
        let points = image.contour.iter();
        let points: Vec<_> = points
            .map(|(x, y)| (scaled(width, *x), scaled(height, *y)))
            .collect();
        let top = points.iter().map(|p| p.1).min().unwrap_or(0);
        let bottom = points.iter().map(|p| p.1).max().unwrap_or(0);
        // shortcut: text does not go into hollows between the outermost edges, let it when a document with wrapThrough shows it
        let strips = (top..bottom).step_by(STRIP as usize).filter_map(|start| {
            let end = (start + STRIP).min(bottom);
            let (from, to) = extent(&points, start, end)?;
            Some(area(from, to, start, end))
        });
        strips.collect()
    }

    /// Pictures behind the text are drawn first and those in front of it last.
    fn layer(&self) -> u8 {
        let float = match self {
            Self::Picture { image, .. } => image.float,
            _ => None,
        };
        match float.map(|f| f.wrap) {
            Some(Wrap::Behind) => 0,
            Some(Wrap::Below(..) | Wrap::Around(_) | Wrap::AroundWidest(_)) | None => 1,
            Some(Wrap::InFront) => 2,
        }
    }
}

/// Height of the strips a contour is cut into, a fifth of a point. Higher ones move line ends.
const STRIP: i32 = 20;

/// The leftmost and rightmost place of the outline between two heights.
fn extent(points: &[(i32, i32)], top: i32, bottom: i32) -> Option<(i32, i32)> {
    let edges = points.iter().zip(points.iter().cycle().skip(1));
    let near = edges.filter(|(a, b)| a.1.min(b.1) < bottom && a.1.max(b.1) > top);
    let ends = near.flat_map(|(a, b)| {
        if a.1 == b.1 {
            return [a.0, b.0];
        }
        [top, bottom].map(|y| {
            let y = y.clamp(a.1.min(b.1), a.1.max(b.1));
            let (dx, dy) = (i64::from(b.0 - a.0), i64::from(b.1 - a.1));
            a.0 + (dx * i64::from(y - a.1) / dy) as i32
        })
    });
    let ends: Vec<i32> = ends.collect();
    Some((*ends.iter().min()?, *ends.iter().max()?))
}

/// Where something of this size starts in an area.
fn place(spot: Spot, start: i32, room: i32, size: i32) -> i32 {
    match spot {
        Spot::Offset(v) => start + v.clamp(-31680, 31680) * TWIP,
        Spot::Start => start,
        Spot::Center => start + (room - size) / 2,
        Spot::End => start + room - size,
    }
}

/// The floating pictures of a paragraph.
fn floats<'a>(p: &'a Paragraph, styles: &'a Styles) -> impl Iterator<Item = &'a Arc<Image>> {
    let image = |inline: &Inline| match inline {
        Inline::Opaque { source, .. } => styles.images.get(&source.start),
        Inline::Text { .. } => None,
    };
    let images = p.inlines.iter().filter_map(image);
    images.filter(|image| image.float.is_some())
}

/// A part that is never divided between pages.
#[derive(Clone)]
struct Piece {
    before: i32,
    height: i32,
    /// Part of the height that may hang over the end of a page.
    spare: i32,
    /// Part of `spare` that is left out at the end of a cell.
    cut: i32,
    after: i32,
    items: Vec<Item>,
    /// Stays on one page with the piece after it.
    with_next: bool,
    /// Does so, too, unless all pieces that are kept like this need more than a page.
    keeps: bool,
    ends_page: bool,
}

/// What text that is laid out next has to keep off.
#[derive(Default)]
struct Beside {
    /// Space below the paragraph before, which the space above the next one may share.
    above: i32,
    /// From the left edge of the text, and from where `y` counts.
    areas: Vec<Area>,
    y: i32,
    /// Not known in cells, whose place on the page is not known either.
    section: Option<Section>,
    /// Where new pages start, as `y` goes on counting.
    starts: Vec<i32>,
    /// Room for pictures of paragraphs further down, by the id of the picture.
    ahead: Vec<(usize, Area)>,
}

impl Beside {
    /// Adds the pictures of a paragraph or piece that starts at `y`.
    fn add(&mut self, items: &[Item], y: i32) {
        for item in items {
            let Item::Picture { image, .. } = item else {
                continue;
            };
            self.ahead.retain(|(id, _)| *id != image.id);
            let item = item.clone();
            // A picture takes room only on the page of its paragraph.
            let start = self.starts.iter().rev().find(|start| **start <= y);
            let end = self.starts.iter().find(|start| **start > y);
            let item = match &self.section {
                Some(s) => {
                    let left = s.left as i32 * TWIP;
                    let above = start.map_or(0, |start| start - s.top as i32 * TWIP);
                    item.moved(left, y - above).settled(s).moved(-left, above)
                }
                None => match &item {
                    Item::Picture { image, .. }
                        if image.float.is_some_and(|f| f.y.0 != Origin::Paragraph) =>
                    {
                        continue;
                    }
                    _ => item.moved(0, y),
                },
            };
            self.areas.extend(item.areas().into_iter().map(|a| Area {
                top: start.map_or(a.top, |start| a.top.max(*start)),
                bottom: end.map_or(a.bottom, |end| a.bottom.min(*end)),
                ..a
            }));
        }
    }
}

/// Height of pieces below each other.
fn total(pieces: &[Piece]) -> i32 {
    let each = pieces.iter().flat_map(|p| [p.before, p.height, p.after]);
    each.fold(0i32, i32::saturating_add)
}

#[derive(Clone)]
struct CellBox {
    x: i32,
    width: i32,
    /// Room to the left of the text.
    margin: i32,
    align: CellAlign,
    /// Height of the rows below that a merged cell goes on to.
    below: i32,
    pieces: Vec<Piece>,
    fill: Option<u32>,
    left: Option<Border>,
    right: Option<Border>,
    top: Vec<Edge>,
    bottom: Vec<Edge>,
    /// Borders above and below where a page ends within the cell.
    ends: [Option<Border>; 2],
}

/// Part of a horizontal border: where it starts, its length and look.
type Edge = (i32, i32, Border);

struct RowBox {
    cells: Vec<CellBox>,
    /// Room for half of the widest border above and below. Rows meet in the middle of it.
    halves: (i32, i32),
    least: i32,
    is_header: bool,
    keep_whole: bool,
}

struct Cached {
    block: Arc<Block>,
    label: Option<Label>,
    /// The page numbers in it.
    fields: Vec<String>,
    areas: Vec<Area>,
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
    /// Of the document being laid out. An edit can change those of paragraphs further down.
    labels: HashMap<NodeId, Label>,
    /// Text of floating shapes, by the id of the shape.
    shapes: HashMap<usize, Vec<Item>>,
    /// Page numbers in the text, by the start of their object. The next layout starts with them.
    fields: HashMap<usize, String>,
    round: u64,
}

impl Cache {
    fn start(&mut self, document: &Document) {
        let styles = &document.styles;
        self.labels = document.labels();
        // Equal pointers are compared first, so this is cheap while the styles stay.
        if self.styles != *styles {
            self.paragraphs.clear();
            self.shapes.clear();
            self.styles = styles.clone();
        }
        self.round += 1;
    }

    fn shape_text(&mut self, image: &Image, fonts: &mut Fonts) -> Vec<Item> {
        if image.shape.is_none() {
            return Vec::new();
        }
        let text = self.shapes.entry(image.id);
        text.or_insert_with(|| shape_text(image, fonts)).clone()
    }

    /// Forgets paragraphs that are gone.
    fn finish(&mut self) {
        let round = self.round;
        self.paragraphs.retain(|_, cached| cached.round == round);
    }

    /// `block` has to be a paragraph.
    fn lines(
        &mut self,
        block: &Arc<Block>,
        width: i32,
        on_fill: bool,
        areas: Vec<Area>,
        fonts: &mut Fonts,
    ) -> Vec<Arc<Line>> {
        let Block::Paragraph(p) = &**block else {
            return Vec::new();
        };
        let fields = p.inlines.iter().filter_map(|inline| match inline {
            Inline::Opaque { source, .. } => self.fields.get(&source.start).cloned(),
            Inline::Text { .. } => None,
        });
        let fields: Vec<_> = fields.collect();
        if let Some(cached) = self.paragraphs.get_mut(&(p.id, width))
            && cached.block == *block
            && cached.label.as_ref() == self.labels.get(&p.id)
            && cached.fields == fields
            && cached.areas == areas
        {
            cached.round = self.round;
            return cached.lines.clone();
        }
        let label = self.labels.get(&p.id);
        let numbers = Numbers {
            label,
            fields: Some(&self.fields),
        };
        let lines = paragraph(p, &self.styles, width, on_fill, numbers, &areas, fonts);
        let lines: Vec<_> = lines.into_iter().map(Arc::new).collect();
        let cached = Cached {
            block: block.clone(),
            label: label.cloned(),
            fields,
            areas,
            lines: lines.clone(),
            round: self.round,
        };
        self.paragraphs.insert((p.id, width), cached);
        lines
    }
}

// shortcut: all pages are filled again after an edit, stop at the first unchanged page when that is too slow
pub fn pages(document: &Document, fonts: &mut Fonts, cache: &mut Cache) -> Vec<Page> {
    cache.start(document);
    // shortcut: tables and pictures in cells are left out, add them when a document shows text or a table under a picture
    let mut owners = HashMap::new();
    for block in &document.blocks {
        if let Block::Paragraph(p) = &**block {
            owners.extend(floats(p, &document.styles).map(|image| (image.id, p.id)));
        }
    }
    let mut running = RunningText::default();
    let mut flow = numbered(document, fonts, cache, &owners, &mut running);
    // Page numbers in the text are known only now, and their width can move the text again.
    for _ in 0..3 {
        let found = flow.fields(document);
        if found == cache.fields {
            break;
        }
        cache.fields = found;
        flow = numbered(document, fonts, cache, &owners, &mut running);
    }
    cache.finish();
    let count = flow.pages.len();
    for (page, shown) in flow.pages.iter_mut().zip(&flow.shown) {
        page.items.sort_by_key(Item::layer);
        // Headers and footers are behind the text.
        let mut items = running.items(shown, count, &document.styles, fonts);
        items.append(&mut page.items);
        page.items = items;
    }
    flow.pages
}

/// Fills the pages and numbers them. `owners` are the paragraphs of floating pictures.
fn numbered(
    document: &Document,
    fonts: &mut Fonts,
    cache: &mut Cache,
    owners: &HashMap<usize, NodeId>,
    running: &mut RunningText,
) -> Flow {
    let mut ahead = Vec::new();
    let mut flow = flow(document, fonts, cache, &ahead, running);
    // Text that makes room for a picture further down can move that picture, too.
    for _ in 0..4 {
        let found = flow.reaching_up(owners, &ahead);
        if found == ahead {
            break;
        }
        ahead = found;
        flow = self::flow(document, fonts, cache, &ahead, running);
    }
    flow.change_pages(document);
    flow
}

/// Which header and footer a page shows: those of the first page (0), of even (1) or of odd pages (2).
type Kind = usize;

fn kind_of(number: u32) -> Kind {
    if number.is_multiple_of(2) { 1 } else { 2 }
}

#[derive(Clone, Copy)]
struct Shown {
    section: Section,
    kind: Kind,
    number: u32,
    /// The section starts on the page.
    is_first: bool,
    /// The header, the footer or the page number is left out.
    hides: [bool; 3],
}

/// The header and the footer, as places in `Styles::running`.
fn running(section: &Section, kind: Kind) -> [Option<usize>; 2] {
    [section.headers, section.footers].map(|r| [r.first, r.even, r.odd][kind])
}

fn text_width(s: &Section) -> i32 {
    (s.width as i32 - s.left as i32 - s.right as i32).max(0) * TWIP
}

/// Place in `Styles::running`, width, and the page number and count if they are shown.
type RunningKey = (usize, i32, Option<(u32, NumberStyle)>, Option<usize>);

/// Headers and footers laid out so far with their heights.
#[derive(Default)]
struct RunningText(HashMap<RunningKey, (Vec<Item>, i32)>);

impl RunningText {
    // shortcut: the text of a page does not keep off pictures of its header, add their areas when a document shows it
    fn lay_out(
        &mut self,
        place: usize,
        width: i32,
        number: (u32, NumberStyle),
        count: usize,
        styles: &Styles,
        fonts: &mut Fonts,
    ) -> (Vec<Item>, i32) {
        let Some(document) = styles.running.get(place) else {
            return Default::default();
        };
        let mut fields = document.styles.fields.values();
        let has_page = fields.clone().any(|f| matches!(f, Field::Page(_)));
        let has_count = fields.any(|f| *f == Field::PageCount);
        let key = (
            place,
            width,
            has_page.then_some(number),
            has_count.then_some(count),
        );
        let laid_out = self.0.entry(key).or_insert_with(|| {
            let document = document.with_fields(number, count);
            stacked(&document, width, false, fonts)
        });
        laid_out.clone()
    }

    /// The section as it is on each kind of page, where high headers and footers take room from the text.
    fn setups(&mut self, section: Section, styles: &Styles, fonts: &mut Fonts) -> [Section; 3] {
        std::array::from_fn(|kind| {
            let mut out = section;
            let sides = [
                (&mut out.top, section.header),
                (&mut out.bottom, section.footer),
            ];
            let places = running(&section, kind).into_iter().zip(section.overlaps);
            for ((margin, edge), (place, overlaps)) in sides.into_iter().zip(places) {
                if let (Some(place), false) = (place, overlaps) {
                    let width = text_width(&section);
                    let (_, height) =
                        self.lay_out(place, width, (1, section.numbers), 1, styles, fonts);
                    let height = height.max(0) as u32;
                    *margin = (*margin).max(edge.saturating_add(height.div_ceil(TWIP as u32)));
                }
            }
            // Something of the text has to stay on the page.
            out.top = out.top.min(section.height.max(section.top));
            out.bottom = out.bottom.min(section.height.max(section.bottom));
            out
        })
    }

    /// What a page shows around its text.
    fn items(
        &mut self,
        shown: &Shown,
        count: usize,
        styles: &Styles,
        fonts: &mut Fonts,
    ) -> Vec<Item> {
        let s = &shown.section;
        let (width, height) = (s.width as i32 * TWIP, s.height as i32 * TWIP);
        let mut items = Vec::new();
        let mut lines = Vec::new();
        let numbers = s.page_numbers.map(|r| [r.first, r.even, r.odd][shown.kind]);
        let places = running(s, shown.kind).into_iter().chain(numbers);
        for (i, place) in places.enumerate() {
            let Some(place) = place.filter(|_| !shown.hides[i.min(2)]) else {
                continue;
            };
            let number = (shown.number, s.numbers);
            let (found, room) = self.lay_out(place, text_width(s), number, count, styles, fonts);
            // The room between the edge and the text, and where it is used if nothing is said.
            let (top, bottom, align) = match i % 2 {
                0 => (s.header, s.top, CellAlign::Top),
                _ => (
                    s.height.saturating_sub(s.bottom),
                    s.height.saturating_sub(s.footer),
                    CellAlign::Bottom,
                ),
            };
            let (top, bottom) = (top as i32 * TWIP, bottom as i32 * TWIP);
            let align = styles.running_aligns.get(&place).copied().unwrap_or(align);
            let y = match align {
                CellAlign::Top => top,
                CellAlign::Center => top + (bottom - top).saturating_sub(room) / 2,
                CellAlign::Bottom => bottom.saturating_sub(room),
            };
            for item in found {
                match item.moved(s.left as i32 * TWIP, y).settled(s) {
                    // As a box it cannot be edited, unlike the lines of the text.
                    Item::Line { x, y, line, .. } => lines.push((x, y, (*line).clone())),
                    item => items.push(item),
                }
            }
        }
        if !lines.is_empty() {
            items.push(Item::Box {
                x: 0,
                y: 0,
                width,
                height,
                lines,
            });
        }
        items.sort_by_key(Item::layer);
        items
    }
}

/// Fills the pages once. Text keeps off the pictures `ahead` before their paragraphs are reached.
fn flow(
    document: &Document,
    fonts: &mut Fonts,
    cache: &mut Cache,
    ahead: &[Taken],
    running: &mut RunningText,
) -> Flow {
    let styles = &document.styles;
    let setups = running.setups(styles.last_section, styles, fonts);
    let mut flow = Flow::new(setups, ahead.to_vec());
    let mut is_first = true;
    let mut last = None;
    let ends_section = |b: &Arc<Block>| matches!(&**b, Block::Paragraph(p) if p.ends_section);
    for blocks in document.blocks.split_inclusive(ends_section) {
        let section = match blocks.last().map(|b| &**b) {
            Some(Block::Paragraph(p)) if p.ends_section => styles.sections.get(&p.source.start),
            _ => None,
        };
        let section = *section.unwrap_or(&styles.last_section);
        let setups = running.setups(section, styles, fonts);
        if is_first {
            flow = Flow::new(setups, ahead.to_vec());
            is_first = false;
        } else {
            flow.enter(setups);
        }
        let width = flow.text_width();
        // Where the paragraphs start that wait for the one they are kept with.
        let mut from = 0;
        for (i, block) in blocks.iter().enumerate() {
            match &**block {
                Block::Paragraph(p) => {
                    // The second half of a split paragraph has the same source.
                    let is_new = last.replace(p.source.start) != Some(p.source.start);
                    let format = styles.layout(p);
                    if is_new && styles.breaks_before.contains(&p.source.start)
                        || format.page_break_before == Some(true)
                    {
                        flow.text(&blocks[from..i], 0, styles, fonts, cache);
                        from = i;
                        flow.is_ended |= !flow.at_top();
                    }
                    if format.keep_next != Some(true) {
                        flow.text(&blocks[from..=i], 0, styles, fonts, cache);
                        from = i + 1;
                    }
                }
                Block::Table(t) => {
                    let rows = rows(t, styles, width, false, fonts, cache);
                    let start = rows.first().map_or(0, least_start);
                    flow.text(&blocks[from..i], start, styles, fonts, cache);
                    from = i + 1;
                    flow.pass_pictures(start);
                    flow.table(t.id, rows);
                }
            }
        }
        flow.text(&blocks[from..], 0, styles, fonts, cache);
    }
    flow
}

/// Lays out a document that stands on a page as one part. Returns its items and height.
fn stacked(document: &Document, width: i32, on_fill: bool, fonts: &mut Fonts) -> (Vec<Item>, i32) {
    let mut cache = Cache::default();
    cache.start(document);
    let mut beside = Beside::default();
    let (blocks, styles) = (&document.blocks, &document.styles);
    let pieces = pieces(
        blocks,
        styles,
        width,
        on_fill,
        &mut beside,
        fonts,
        &mut cache,
    );
    let height = total(&pieces);
    let mut items = Vec::new();
    let mut y = 0i32;
    for piece in pieces {
        y = y.saturating_add(piece.before);
        items.extend(piece.items.into_iter().map(|item| item.moved(0, y)));
        y = y.saturating_add(piece.height).saturating_add(piece.after);
    }
    (items, height)
}

/// The text of a shape or the parts of a group, from its top left corner.
pub(crate) fn shape_text(image: &Image, fonts: &mut Fonts) -> Vec<Item> {
    let Some(shape) = &image.shape else {
        return Vec::new();
    };
    if let Some(equation) = &shape.equation {
        let room = (length(image.width), length(image.height));
        return equation::items(equation, room, fonts);
    }
    let Some(document) = &shape.text else {
        let place = |v: i32| v.clamp(-31680, 31680) * TWIP;
        let parts = shape.parts.iter().map(|part| Item::Picture {
            x: place(part.x),
            y: place(part.y),
            image: part.image.clone(),
            text: shape_text(&part.image, fonts),
        });
        return parts.collect();
    };
    let [top, right, bottom, left] = {
        let m = &shape.margins;
        [m.top, m.right, m.bottom, m.left].map(length)
    };
    let width = (length(image.width) - left - right).max(0);
    let (items, height) = stacked(document, width, shape.fill.is_some(), fonts);
    // Text that is too high starts at the top, so its beginning can be read.
    let free = (length(image.height) - top - bottom - height).max(0);
    let y = match shape.align {
        CellAlign::Top => top,
        CellAlign::Center => top + free / 2,
        CellAlign::Bottom => top + free,
    };
    let mut items: Vec<_> = items.into_iter().map(|i| i.moved(left, y)).collect();
    items.sort_by_key(Item::layer);
    items
}

/// Lays out blocks below each other, starting at the left edge.
fn pieces(
    blocks: &[Arc<Block>],
    styles: &Styles,
    width: i32,
    on_fill: bool,
    beside: &mut Beside,
    fonts: &mut Fonts,
    cache: &mut Cache,
) -> Vec<Piece> {
    let mut out: Vec<Piece> = Vec::new();
    let mut done = 0;
    for block in blocks {
        beside.y = beside.y.saturating_add(total(&out[done..]));
        done = out.len();
        let p = match &**block {
            Block::Paragraph(p) => p,
            Block::Table(t) => {
                // shortcut: rows of a table inside a cell are not split, split them when a document shows it
                let rows = rows(t, styles, width, on_fill, fonts, cache);
                let count = rows.len();
                let ends = rows.first().zip(rows.last());
                let (above, below) = ends.map_or((0, 0), |(a, b)| (a.halves.0, b.halves.1));
                for (i, mut row) in rows.into_iter().enumerate() {
                    // The rows may end up on different pages, so no text may reach into the next.
                    row.cells.iter_mut().for_each(|c| c.below = 0);
                    let (mut items, front, height, _) =
                        fill(row.cells, row.halves, row.least, i32::MAX, true);
                    items.extend(front);
                    out.push(Piece {
                        before: if i == 0 { above } else { 0 },
                        height,
                        spare: 0,
                        cut: 0,
                        after: if i + 1 == count { below } else { 0 },
                        items,
                        with_next: false,
                        keeps: false,
                        ends_page: false,
                    });
                }
                beside.above = 0;
                continue;
            }
        };
        let format = styles.layout(p);
        let space = |v: Option<u32>| v.unwrap_or(0) as i32 * TWIP;
        // Word only leaves the larger of the spaces between two paragraphs.
        let shared = match styles.profile == Profile::Word && !styles.adds_spaces {
            true => beside.above,
            false => 0,
        };
        let space_before = (space(format.space_before) - shared).max(0);
        let no_widows = format.widow_control;
        let no_widows = no_widows.unwrap_or(styles.profile == Profile::Word);
        let start = out.len();
        // Pictures next to the paragraph: those over the text, and those the text makes room for.
        let mut over = Vec::new();
        let mut between = Vec::new();
        for image in floats(p, styles) {
            let Some(float) = image.float else {
                continue;
            };
            let text = cache.shape_text(image, fonts);
            let item = |y| Item::Picture {
                x: place(float.x.1, 0, width, length(image.width)),
                y,
                image: image.clone(),
                text,
            };
            let top = place(float.y.1, 0, 0, 0);
            match float.wrap {
                Wrap::Below(above, below) => {
                    let (above, below) = (length(above), length(below));
                    let height = above + length(image.height) + below;
                    between.push((top - above, height, item(above)));
                }
                Wrap::InFront | Wrap::Behind | Wrap::Around(_) | Wrap::AroundWidest(_) => {
                    over.push(item(top))
                }
            }
        }
        let top = beside.y.saturating_add(space_before);
        beside.add(&over, top);
        let ahead = beside.ahead.iter().map(|(_, area)| area);
        let areas = beside.areas.iter().chain(ahead);
        let areas = areas.filter(|a| a.bottom > top);
        let areas = areas.map(|a| Area {
            top: a.top.saturating_sub(top),
            bottom: a.bottom.saturating_sub(top),
            ..*a
        });
        let lines = cache.lines(block, width, on_fill, areas.collect(), fonts);
        let count = lines.len();
        between.sort_by_key(|(top, ..)| *top);
        let mut between = between.into_iter().peekable();
        // Bottom of what is placed, from the top of the paragraph.
        let mut y = 0i32;
        for (i, line) in lines.into_iter().enumerate() {
            let height = line.height.saturating_add(line.skip);
            let end = |y: i32| y.saturating_add(height);
            while let Some((top, size, item)) = between.next_if(|(top, ..)| *top < end(y)) {
                out.push(picture(top - y, size, item, true));
                y = y.max(top).saturating_add(size);
            }
            y = end(y);
            out.push(Piece {
                before: 0,
                height,
                spare: line.spare,
                cut: line.cut,
                after: 0,
                with_next: no_widows
                    && !line.ends_page
                    && i + 1 < count
                    && (i == 0 || i + 2 == count),
                keeps: !line.ends_page
                    && match i + 1 < count {
                        true => format.keep_lines == Some(true),
                        false => format.keep_next == Some(true),
                    },
                ends_page: line.ends_page,
                items: vec![Item::Line {
                    node: p.id,
                    x: 0,
                    y: line.skip,
                    line,
                }],
            });
        }
        // The space after the paragraph starts below its text, so pictures may reach into it.
        let end = y.saturating_add(space(format.space_after));
        for (top, height, item) in between {
            out.push(picture(top - y, height, item, false));
            y = y.max(top).saturating_add(height);
        }
        if let Some(first) = out.get_mut(start) {
            first.before = first.before.saturating_add(space_before);
            first.items.extend(over);
        }
        if let Some(last) = out.last_mut() {
            last.after = end.saturating_sub(y).max(0);
            beside.above = if last.ends_page { 0 } else { last.after };
        }
    }
    beside.y = beside.y.saturating_add(total(&out[done..]));
    out
}

/// A picture between lines, `gap` below the last one.
fn picture(gap: i32, height: i32, item: Item, with_next: bool) -> Piece {
    Piece {
        before: gap.max(0),
        height,
        spare: 0,
        cut: 0,
        after: 0,
        items: vec![item],
        with_next,
        keeps: false,
        ends_page: false,
    }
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
    on_fill: bool,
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
    let continued: Vec<_> = (0..=t.rows.len()).map(continued).collect();
    let lines: Vec<_> = (0..=t.rows.len())
        .map(|line| horizontal(t, line, columns.len()))
        .collect();
    let edges = |line: usize, from: usize, to: usize| -> Vec<Edge> {
        let mut out: Vec<Edge> = Vec::new();
        let mut x = sum(&columns[..from]);
        for column in from..to {
            let width = columns[column];
            if let Some(border) = lines[line][column] {
                match out.last_mut() {
                    Some(last) if last.0 + last.1 == x && last.2 == border => last.1 += width,
                    _ => out.push((x, width, border)),
                }
            }
            x = x.saturating_add(width);
        }
        out
    };
    let mut out = Vec::new();
    for (i, row) in t.rows.iter().enumerate() {
        let mut at = 0;
        let mut cells = Vec::new();
        for (k, cell) in row.cells.iter().enumerate() {
            let width = sum(&columns[at..at + cell.span]);
            let blocks = if cell.continues {
                &[]
            } else {
                &cell.blocks[..]
            };
            let side = |twips: u32| twips.min(31680) as i32 * TWIP;
            let margins = &cell.margins;
            let room = width - side(margins.left) - side(margins.right);
            let on_fill = on_fill || cell.fill.is_some();
            let mut beside = Beside::default();
            let room = room.max(0);
            let mut pieces = pieces(blocks, styles, room, on_fill, &mut beside, fonts, cache);
            // A cell is as high as the pictures in it.
            let bottom = beside.areas.iter().map(|a| a.bottom).max();
            if let (Some(bottom), Some(last)) = (bottom, pieces.last_mut()) {
                let more = bottom.saturating_sub(beside.y).max(0);
                last.height = last.height.saturating_add(more);
            }
            if let Some(first) = pieces.first_mut() {
                first.before = first.before.saturating_add(side(margins.top));
            }
            if let Some(last) = pieces.last_mut() {
                last.height -= last.cut;
                last.spare -= last.cut;
                last.after = last.after.saturating_add(side(margins.bottom));
            }
            cells.push(CellBox {
                x: sum(&columns[..at]),
                width,
                margin: side(margins.left),
                align: cell.align,
                below: 0,
                pieces,
                fill: cell.fill,
                left: wider(
                    k.checked_sub(1).and_then(|k| row.cells[k].borders.right),
                    cell.borders.left,
                ),
                right: wider(
                    cell.borders.right,
                    row.cells.get(k + 1).and_then(|c| c.borders.left),
                ),
                top: edges(i, at, at + cell.span),
                bottom: edges(i + 1, at, at + cell.span),
                ends: [cell.borders.top, cell.borders.bottom],
            });
            at += cell.span;
        }
        let half = |line: usize| match styles.profile {
            // Hangul draws borders over the cells.
            Profile::Hwp => 0,
            Profile::Word => {
                let widths = lines[line].iter().flatten().map(|b| b.width as i32);
                widths.max().unwrap_or(0) / 2
            }
        };
        out.push(RowBox {
            cells,
            halves: (half(i), half(i + 1)),
            least: row.height.min(31680) as i32 * TWIP,
            is_header: row.is_header,
            keep_whole: row.keep_whole,
        });
    }
    // From the last row up, as a merged cell needs the heights of the rows below.
    let mut heights = vec![0; out.len()];
    for i in (0..out.len()).rev() {
        let mut at = 0;
        for (cell, placed) in t.rows[i].cells.iter().zip(&mut out[i].cells) {
            if !cell.continues {
                let rows = (i + 1..heights.len()).take_while(|row| continued[*row].contains(&at));
                placed.below = rows.fold(0i32, |a, row| a.saturating_add(heights[row]));
            }
            at += cell.span;
        }
        let row = &out[i];
        let fits = row
            .cells
            .iter()
            .map(|c| fitting(&c.pieces, row.halves, i32::MAX, true));
        heights[i] = row_height(&row.cells, &fits.collect::<Vec<_>>(), row.least, i32::MAX).0;
    }
    out
}

fn wider(a: Option<Border>, b: Option<Border>) -> Option<Border> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.width > a.width { b } else { a }),
        _ => a.or(b),
    }
}

/// Borders above the row `line` by grid column, or below the last row.
fn horizontal(t: &Table, line: usize, columns: usize) -> Vec<Option<Border>> {
    let mut out = vec![None; columns];
    let above = line.checked_sub(1).map(|row| &t.rows[row]);
    let rows = [(above, true), (t.rows.get(line), false)];
    for (row, is_above) in rows {
        let mut at = 0;
        for cell in row.map_or(&[][..], |r| &r.cells) {
            let borders = &cell.borders;
            for column in &mut out[at..at + cell.span] {
                *column = match (is_above, cell.continues && line > 0) {
                    (true, _) => borders.bottom,
                    // No line goes through a merged cell.
                    (false, true) => None,
                    (false, false) => wider(*column, borders.top),
                };
            }
            at += cell.span;
        }
    }
    out
}

/// The height of a row, and whether its merged cells may use the rows below.
/// They may when all of those fit into `room` too. If not, the row grows to hold their text.
fn row_height(cells: &[CellBox], fits: &[(usize, i32)], least: i32, room: i32) -> (i32, bool) {
    let all = || cells.iter().zip(fits);
    let single = all().filter(|(c, _)| c.below == 0).map(|(_, f)| f.1).max();
    let height = single.unwrap_or(0).max(least.min(room));
    let is_open = all().all(|(c, f)| {
        f.0 == c.pieces.len() && (c.below == 0 || height.saturating_add(c.below) <= room)
    });
    let needed = |(c, f): (&CellBox, &(usize, i32))| f.1 - if is_open { c.below } else { 0 };
    (all().map(needed).fold(height, i32::max), is_open)
}

/// The least height of a row that can stand at the end of a page.
fn least_start(row: &RowBox) -> i32 {
    if row.keep_whole {
        let fits = row.cells.iter();
        let fits = fits.map(|c| fitting(&c.pieces, row.halves, i32::MAX, true));
        return row_height(&row.cells, &fits.collect::<Vec<_>>(), row.least, i32::MAX).0;
    }
    let first = row.cells.iter().filter_map(|c| c.pieces.first());
    let first = first.map(|p| p.before.saturating_add(p.height)).max();
    first
        .unwrap_or(0)
        .saturating_add(row.halves.0 + row.halves.1)
}

/// How many pieces of a cell fit into `room`, and the height they take with half of the borders.
fn fitting(pieces: &[Piece], halves: (i32, i32), room: i32, force: bool) -> (usize, i32) {
    let room = room.saturating_sub(halves.1);
    let mut height = halves.0;
    for (i, piece) in pieces.iter().enumerate() {
        let end = height
            .saturating_add(piece.before)
            .saturating_add(piece.height);
        let below = end.saturating_add(piece.after);
        // The last piece goes on if the space below it does not fit, but a single one may stay.
        let is_last = i > 0 && i + 1 == pieces.len();
        let needed = if is_last { below } else { end };
        if needed.saturating_sub(piece.spare) > room && !(force && i == 0) {
            return (i, height.saturating_add(halves.1));
        }
        height = below.min(room.max(end.saturating_sub(piece.spare)));
    }
    (pieces.len(), height.saturating_add(halves.1))
}

/// Draws as much of a row as fits. Returns the backgrounds, the items in front of them, their height
/// and what is left of the cells.
/// With `force`, every cell gets at least one piece.
fn fill(
    cells: Vec<CellBox>,
    halves: (i32, i32),
    least: i32,
    room: i32,
    force: bool,
) -> (Vec<Item>, Vec<Item>, i32, Option<Vec<CellBox>>) {
    let fits: Vec<_> = cells
        .iter()
        .map(|c| fitting(&c.pieces, halves, room, force))
        .collect();
    let (height, is_open) = row_height(&cells, &fits, least, room);
    let is_split = cells.iter().zip(&fits).any(|(c, f)| f.0 < c.pieces.len());
    let mut backgrounds = Vec::new();
    let mut items = Vec::new();
    let mut left = Vec::new();
    for (mut cell, (count, used)) in cells.into_iter().zip(fits) {
        let rest = cell.pieces.split_off(count);
        let free = match is_split {
            true => 0,
            false => height + if is_open { cell.below } else { 0 } - used,
        };
        let mut y = halves.0
            + match cell.align {
                CellAlign::Top => 0,
                CellAlign::Center => free / 2,
                CellAlign::Bottom => free,
            };
        for piece in cell.pieces {
            y = y.saturating_add(piece.before);
            let moved = piece.items.into_iter();
            items.extend(moved.map(|item| item.moved(cell.x + cell.margin, y)));
            y = y.saturating_add(piece.height).saturating_add(piece.after);
        }
        if let Some(color) = cell.fill {
            backgrounds.push(Item::Rule {
                x: cell.x,
                y: 0,
                width: cell.width,
                height,
                color,
            });
        }
        for (x, border) in [(cell.x, cell.left), (cell.x + cell.width, cell.right)] {
            if let Some(Border { width, color }) = border {
                let width = width as i32;
                items.push(Item::Rule {
                    x: x - width / 2,
                    y: 0,
                    width,
                    height,
                    color,
                });
            }
        }
        let [above, below] = cell
            .ends
            .map(|b| b.map(|b| (cell.x, cell.width, b)).into_iter().collect());
        let bottom = if is_split { below } else { cell.bottom.clone() };
        for (y, edges) in [(0, &cell.top), (height, &bottom)] {
            for (x, length, border) in edges {
                let width = border.width as i32;
                items.push(Item::Rule {
                    x: x - width / 2,
                    y: y - width / 2,
                    width: length + width,
                    height: width,
                    color: border.color,
                });
            }
        }
        left.push(CellBox {
            pieces: rest,
            top: above,
            ..cell
        });
    }
    (backgrounds, items, height, is_split.then_some(left))
}

/// Room that a picture takes: the page, the id of the picture and the area, measured like those of `Flow`.
type Taken = (usize, usize, Area);

struct Flow {
    pages: Vec<Page>,
    /// Pictures that are not drawn yet, where they were when the pages were filled before.
    ahead: Vec<Taken>,
    drawn: Vec<Taken>,
    /// The section on each kind of page.
    setups: [Section; 3],
    /// The first page of the section and its number.
    first: (usize, u32),
    /// What each page shows around its text.
    shown: Vec<Shown>,
    /// The pages that tables start on.
    tables: HashMap<NodeId, usize>,
    /// The section as it is on this page.
    section: Section,
    y: i32,
    /// Room that pictures on this page take, from the left edge of the text and the top of the page.
    areas: Vec<Area>,
    /// Where the content of the page starts, below repeated header rows.
    start: i32,
    /// Space below the last paragraph, which the space above the next one may share.
    above: i32,
    /// The next piece goes on a new page.
    is_ended: bool,
    /// The page was started because the one before was full.
    is_overflow: bool,
}

impl Flow {
    fn new(setups: [Section; 3], ahead: Vec<Taken>) -> Self {
        let mut flow = Self {
            pages: Vec::new(),
            ahead,
            drawn: Vec::new(),
            setups,
            first: (0, setups[0].first_number.unwrap_or(1)),
            shown: Vec::new(),
            tables: HashMap::new(),
            section: setups[0],
            y: 0,
            areas: Vec::new(),
            start: 0,
            above: 0,
            is_ended: false,
            is_overflow: false,
        };
        flow.new_page(false);
        flow
    }

    /// How the section looks on a page, which may be one that is not there yet.
    fn on_page(&self, page: usize) -> Shown {
        let (first, number) = self.first;
        let number = number.saturating_add(page.saturating_sub(first) as u32);
        let is_first = page == first;
        let section = &self.setups[0];
        let kind = match is_first && section.has_first {
            true => 0,
            false => kind_of(number),
        };
        Shown {
            section: self.setups[kind],
            kind,
            number,
            is_first,
            hides: section.hides_first.map(|hides| hides && is_first),
        }
    }

    /// Applies what blocks change about their pages, which are known when all are filled.
    // shortcut: the text keeps the room it had for the header, which Hangul sets apart from it anyway
    fn change_pages(&mut self, document: &Document) {
        let styles = &document.styles;
        if styles.page_changes.is_empty() {
            return;
        }
        // Where the changes stand in the text, by the paragraph that has them now.
        let mut marks: HashMap<NodeId, Vec<(usize, NodeId)>> = HashMap::new();
        for p in document.paragraphs() {
            let mut at = 0;
            for inline in &p.inlines {
                if let Inline::Opaque { source, .. } = inline
                    && let Some(owner) = styles.page_marks.get(&source.start)
                {
                    marks.entry(p.id).or_default().push((at, *owner));
                }
                at += inline.len();
            }
        }
        let mut starts = std::mem::take(&mut self.tables);
        for (i, page) in self.pages.iter().enumerate() {
            for item in &page.items {
                let Item::Line { node, line, .. } = item else {
                    continue;
                };
                starts.entry(*node).or_insert(i);
                for (at, owner) in marks.get(node).into_iter().flatten() {
                    if line.range.start <= *at {
                        starts.insert(*owner, i);
                    }
                }
            }
        }
        let mut numbers = HashMap::new();
        let mut sections = HashMap::new();
        for (node, change) in &styles.page_changes {
            let Some(page) = starts.get(node) else {
                continue;
            };
            for (hides, more) in self.shown[*page].hides.iter_mut().zip(change.hides) {
                *hides |= more;
            }
            if let Some(number) = change.number {
                numbers.insert(*page, number);
            }
            if let Some(section) = change.section {
                sections.insert(*page, section);
            }
        }
        let mut last = None;
        let mut around = None;
        for (i, shown) in self.shown.iter_mut().enumerate() {
            around = around.filter(|_| !shown.is_first);
            around = sections.get(&i).copied().or(around);
            if let Some(from) = around {
                shown.section = Section {
                    headers: from.headers,
                    footers: from.footers,
                    page_numbers: from.page_numbers,
                    ..shown.section
                };
            }
            let is_restart = shown.is_first && shown.section.first_number.is_some();
            let counted = last.filter(|_| !is_restart);
            let counted = counted.map(|n: u32| n.saturating_add(1));
            shown.number = numbers.get(&i).copied().or(counted).unwrap_or(shown.number);
            if shown.kind != 0 {
                shown.kind = kind_of(shown.number);
            }
            last = Some(shown.number);
        }
    }

    /// What the page numbers in the text show, by the start of their object.
    fn fields(&self, document: &Document) -> HashMap<usize, String> {
        let styles = &document.styles;
        let mut out = HashMap::new();
        if styles.fields.is_empty() {
            return out;
        }
        let mut places: HashMap<NodeId, Vec<(usize, usize, Field)>> = HashMap::new();
        for p in document.paragraphs() {
            let mut at = 0;
            for inline in &p.inlines {
                if let Inline::Opaque {
                    source,
                    kind: OpaqueKind::Object,
                } = inline
                    && let Some(field) = styles.fields.get(&source.start)
                {
                    let place = (at, source.start, *field);
                    places.entry(p.id).or_default().push(place);
                }
                at += inline.len();
            }
        }
        for (page, shown) in self.pages.iter().zip(&self.shown) {
            for item in &page.items {
                let Item::Line { node, line, .. } = item else {
                    continue;
                };
                for (at, start, field) in places.get(node).into_iter().flatten() {
                    if line.range.contains(at) {
                        let number = (shown.number, shown.section.numbers);
                        // Header rows are repeated, and the first copy counts.
                        out.entry(*start)
                            .or_insert_with(|| field.show(number, self.pages.len()));
                    }
                }
            }
        }
        out
    }

    fn new_page(&mut self, is_overflow: bool) {
        let shown = self.on_page(self.pages.len());
        self.section = shown.section;
        self.shown.push(shown);
        self.pages.push(Page {
            width: self.section.width as i32 * TWIP,
            height: self.section.height as i32 * TWIP,
            items: Vec::new(),
        });
        self.y = self.section.top as i32 * TWIP;
        self.start = self.y;
        self.areas.clear();
        self.above = 0;
        self.is_ended = false;
        self.is_overflow = is_overflow;
    }

    fn enter(&mut self, setups: [Section; 3]) {
        let section = &setups[0];
        let size = |s: &Section| (s.width, s.height);
        let goes_on = section.continuous && size(section) == size(&self.section);
        let first = self.pages.len() - usize::from(goes_on);
        let number = section.first_number;
        self.first = (first, number.unwrap_or(self.on_page(first).number));
        self.setups = setups;
        if goes_on {
            self.section = self.on_page(first).section;
        } else {
            self.new_page(false);
        }
    }

    fn text_width(&self) -> i32 {
        text_width(&self.section)
    }

    fn bottom(&self) -> i32 {
        (self.section.height as i32 - self.section.bottom as i32) * TWIP
    }

    fn at_top(&self) -> bool {
        self.y == self.start
    }

    fn draw(&mut self, items: Vec<Item>) {
        let (x, y) = (self.section.left as i32 * TWIP, self.y);
        let number = self.pages.len().saturating_sub(1);
        if let Some(page) = self.pages.last_mut() {
            for item in items {
                let item = item.moved(x, y).settled(&self.section);
                if let Item::Picture { image, .. } = &item {
                    self.ahead.retain(|(_, id, _)| *id != image.id);
                    for a in item.areas() {
                        let area = Area {
                            left: a.left.saturating_sub(x),
                            right: a.right.saturating_sub(x),
                            ..a
                        };
                        self.areas.push(area);
                        self.drawn.push((number, image.id, area));
                    }
                }
                page.items.push(item);
            }
        }
    }

    /// The pictures that text above their paragraph, given by `owners`, has to make room for.
    /// Those `ahead` stay, as the text keeps off them already.
    fn reaching_up(&self, owners: &HashMap<usize, NodeId>, ahead: &[Taken]) -> Vec<Taken> {
        let reaches = |(page, id, area): &Taken| {
            let Some(owner) = owners.get(id) else {
                return false;
            };
            let lines = self.pages[*page]
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Line { node, y, line, .. } => Some((node, *y, line.height)),
                    _ => None,
                });
            let mut above = lines.take_while(|(node, ..)| *node != owner);
            above.any(|(_, y, height)| y < area.bottom && y.saturating_add(height) > area.top)
        };
        let found = self.drawn.iter().filter(|taken| reaches(taken));
        let ids: HashSet<usize> = found.chain(ahead).map(|(_, id, _)| *id).collect();
        let taken = self.drawn.iter().filter(|(_, id, _)| ids.contains(id));
        taken.copied().collect()
    }

    /// Lays out paragraphs and places them. `next` is the height that has to follow the last one if
    /// that is kept with it.
    fn text(
        &mut self,
        blocks: &[Arc<Block>],
        next: i32,
        styles: &Styles,
        fonts: &mut Fonts,
        cache: &mut Cache,
    ) {
        let width = self.text_width();
        let mut starts = Vec::new();
        // Lines that move to another page leave the pictures behind, which can move the page ends again.
        for _ in 0..4 {
            let mut beside = self.beside(starts.clone());
            let first = beside.y;
            let pieces = pieces(blocks, styles, width, false, &mut beside, fonts, cache);
            let found = self.page_starts(&pieces, next);
            let new = found.iter().map(|(i, is_overflow)| {
                let y = first.saturating_add(total(&pieces[..*i]));
                // The space above is dropped there, see `place`.
                y.saturating_add(if *is_overflow { pieces[*i].before } else { 0 })
            });
            let new: Vec<_> = new.collect();
            if beside.areas.is_empty() && self.ahead.is_empty() || new == starts {
                return self.place(pieces, &found);
            }
            starts = new;
        }
        let mut beside = self.beside(starts);
        let pieces = pieces(blocks, styles, width, false, &mut beside, fonts, cache);
        let found = self.page_starts(&pieces, next);
        self.place(pieces, &found);
    }

    /// What text that goes on here has to keep off, when new pages begin at `starts`.
    fn beside(&self, starts: Vec<i32>) -> Beside {
        let mut areas = self.areas.clone();
        let mut y = self.y;
        // shortcut: pictures placed on the page count from the top of this one, tell the pages apart when a document with a higher first header shows it
        let mut section = self.section;
        if self.is_ended {
            areas.clear();
            section = self.on_page(self.pages.len()).section;
            y = section.top as i32 * TWIP;
        }
        if let Some(end) = starts.first() {
            areas.iter_mut().for_each(|a| a.bottom = a.bottom.min(*end));
            areas.retain(|a| a.top < a.bottom);
        }
        // Pages count on from the one the text begins on.
        let current = self.pages.len() - usize::from(!self.is_ended);
        let ahead = self.ahead.iter().filter_map(|(page, id, a)| {
            let after = page.checked_sub(current)?;
            let top = self.on_page(*page).section.top as i32 * TWIP;
            let start = match after {
                0 => None,
                _ => Some(*starts.get(after - 1)?),
            };
            let down = start.map_or(0, |start| start - top);
            let from = a.top.saturating_add(down).max(start.unwrap_or(i32::MIN));
            let to = a.bottom.saturating_add(down);
            let to = to.min(starts.get(after).copied().unwrap_or(i32::MAX));
            let area = Area {
                top: from,
                bottom: to,
                ..*a
            };
            (from < to).then_some((*id, area))
        });
        Beside {
            above: if self.is_ended { 0 } else { self.above },
            ahead: ahead.collect(),
            areas,
            y,
            section: Some(section),
            starts,
        }
    }

    /// Moves below the pictures that something `height` high, as wide as the text, would touch.
    fn pass_pictures(&mut self, height: i32) {
        if self.is_ended {
            return;
        }
        let width = self.text_width();
        self.y = self
            .y
            .saturating_add(crate::room(&self.areas, self.y, height.max(1), width).0);
    }

    /// Draws behind everything on the page, as text of a merged cell reaches into the rows below.
    fn draw_behind(&mut self, items: Vec<Item>) {
        let (x, y) = (self.section.left as i32 * TWIP, self.y);
        if let Some(page) = self.pages.last_mut() {
            let moved = items.into_iter().map(|item| item.moved(x, y));
            page.items.splice(0..0, moved);
        }
    }

    /// The pieces that start a new page, and whether they do because the one before is full.
    /// `next` is the height that has to follow the last piece if that is kept with it.
    fn page_starts(&self, pieces: &[Piece], next: i32) -> Vec<(usize, bool)> {
        let mut starts = Vec::new();
        let ends_of = |page: usize| {
            let s = self.on_page(page).section;
            let bottom = s.height as i32 - s.bottom as i32;
            (s.top as i32 * TWIP, bottom * TWIP)
        };
        // The next page and where its text may be.
        let mut number = self.pages.len();
        let mut next_ends = ends_of(number);
        let mut bottom = self.bottom();
        let mut turn = |bottom: &mut i32, ends: &mut (i32, i32)| {
            let top = ends.0;
            *bottom = ends.1;
            number += 1;
            *ends = ends_of(number);
            top
        };
        let (mut y, mut start) = (self.y, self.start);
        let (mut is_ended, mut is_overflow) = (self.is_ended, self.is_overflow);
        // Where the groups end that were last looked at.
        let mut ends = [0; 2];
        for i in 0..pieces.len() {
            if is_ended {
                starts.push((i, false));
                let top = turn(&mut bottom, &mut next_ends);
                (y, start, is_overflow) = (top, top, false);
            }
            let height = |pieces: &[Piece]| {
                let all = pieces.iter().fold(0i32, |a, p| {
                    a.saturating_add(p.before).saturating_add(p.height)
                });
                all.saturating_sub(pieces.last().map_or(0, |p| p.spare))
            };
            let room = bottom - y;
            let page = next_ends.1 - next_ends.0;
            let mut needed = height(&pieces[i..=i]);
            // A picture next to the text moves on with its paragraph if it would leave the page.
            let own = |item: &&Item| matches!(item, Item::Picture { image, .. } if image.float.is_some_and(|f| f.y.0 == Origin::Paragraph));
            let areas = pieces[i].items.iter().filter(own).flat_map(Item::areas);
            let reach = areas.map(|a| a.bottom).max().unwrap_or(0);
            let reach = reach.saturating_add(pieces[i].before);
            if reach <= page {
                needed = needed.max(reach);
            }
            // Pieces that stay together move on together, unless even a whole page is too small.
            for (end, keeps) in ends.iter_mut().zip([false, true]) {
                if i < *end {
                    continue;
                }
                let is_open = |p: &Piece| p.with_next || (keeps && p.keeps);
                let count = pieces[i..].iter().take_while(|p| is_open(p)).count();
                *end = (i + count + 1).min(pieces.len());
                let after = if i + count == pieces.len() { next } else { 0 };
                let group = height(&pieces[i..*end]).saturating_add(after);
                if group <= page {
                    needed = needed.max(group);
                }
            }
            if needed > room && y != start {
                starts.push((i, true));
                let top = turn(&mut bottom, &mut next_ends);
                (y, start, is_overflow) = (top, top, true);
            }
            let piece = &pieces[i];
            if !(y == start && is_overflow) {
                y = y.saturating_add(piece.before);
            }
            y = y.saturating_add(piece.height).saturating_add(piece.after);
            is_ended = piece.ends_page;
        }
        starts
    }

    /// Draws the pieces on this page and the new ones that `starts` tells.
    fn place(&mut self, pieces: Vec<Piece>, starts: &[(usize, bool)]) {
        let mut starts = starts.iter().peekable();
        for (i, piece) in pieces.into_iter().enumerate() {
            if let Some((_, is_overflow)) = starts.next_if(|(at, _)| *at == i) {
                self.new_page(*is_overflow);
            }
            // Word drops the space above a paragraph that moved to a new page.
            if !(self.at_top() && self.is_overflow) {
                self.y = self.y.saturating_add(piece.before);
            }
            self.draw(piece.items);
            self.y = self
                .y
                .saturating_add(piece.height)
                .saturating_add(piece.after);
            self.above = piece.after;
            self.is_ended = piece.ends_page;
        }
    }

    fn table(&mut self, id: NodeId, rows: Vec<RowBox>) {
        if self.is_ended {
            self.new_page(false);
        }
        let ends = rows.first().zip(rows.last());
        let (above, below) = ends.map_or((0, 0), |(a, b)| (a.halves.0, b.halves.1));
        self.open_table(above);
        let count = rows.iter().take_while(|r| r.is_header).count();
        let mut header = (Vec::new(), Vec::new());
        let mut header_height = 0i32;
        for row in &rows[..count] {
            let (behind, items, height, _) =
                fill(row.cells.clone(), row.halves, row.least, i32::MAX, true);
            let moved = |item: Item| item.moved(0, header_height);
            header.0.extend(behind.into_iter().map(moved));
            header.1.extend(items.into_iter().map(moved));
            header_height = header_height.saturating_add(height);
        }
        // Header rows that leave no room for others are not repeated.
        let page = self.bottom() - self.section.top as i32 * TWIP;
        if header_height > page / 2 {
            header = Default::default();
        }
        for (i, row) in rows.into_iter().enumerate() {
            let header = (i >= count).then_some(&header);
            let mut cells = row.cells;
            let mut least = row.least;
            let halves = row.halves;
            // Without a repeated header, the row comes first on the next page.
            let first = header.filter(|(_, items)| !items.is_empty());
            let first = first.map_or(halves.0, |_| above);
            loop {
                // The other half of the border below has to fit, too.
                let room = self.bottom() - self.y - halves.1;
                let fits = |c: &CellBox| fitting(&c.pieces, halves, room, false).0;
                let is_whole = |c: &CellBox| fitting(&c.pieces, halves, i32::MAX, false).1 <= room;
                let is_whole = least <= room && cells.iter().all(is_whole);
                // Nothing may stay, or nothing would go on.
                let is_stuck = cells.iter().any(|c| !c.pieces.is_empty() && fits(c) == 0)
                    || cells.iter().all(|c| fits(c) == c.pieces.len());
                if !is_whole && (row.keep_whole || is_stuck) && !self.at_top() {
                    self.next_table_page(header, header_height, first);
                    continue;
                }
                self.tables.entry(id).or_insert(self.pages.len() - 1);
                let (behind, items, height, left) = fill(cells, halves, least, room, self.at_top());
                self.draw_behind(behind);
                self.draw(items);
                self.y = self.y.saturating_add(height);
                match left {
                    Some(left) => (cells, least) = (left, 0),
                    None => break,
                }
                self.next_table_page(header, header_height, first);
            }
        }
        self.y = self.y.saturating_add(below);
        self.above = 0;
    }

    /// Leaves room for the upper half of the first border.
    fn open_table(&mut self, half: i32) {
        if self.at_top() {
            self.start += half;
        }
        self.y = self.y.saturating_add(half);
    }

    fn next_table_page(&mut self, header: Option<&(Vec<Item>, Vec<Item>)>, height: i32, half: i32) {
        self.new_page(true);
        self.open_table(half);
        if let Some((behind, items)) = header.filter(|(_, items)| !items.is_empty()) {
            self.draw_behind(behind.clone());
            self.draw(items.clone());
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
            ..Section::default()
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
    fn pages_hide_headers_and_change_their_number() {
        let part = |s: &str| {
            Arc::new(Document {
                version: 0,
                blocks: vec![Arc::new(Block::Paragraph(text(1, s)))],
                styles: Arc::default(),
            })
        };
        let sides = |even, odd| model::Running {
            first: None,
            even: Some(even),
            odd: Some(odd),
        };
        let change = model::PageChange {
            hides: [true, false, true],
            number: Some(8),
            section: Some(Section {
                headers: sides(3, 3),
                footers: sides(0, 0),
                ..section()
            }),
        };
        let document = Document {
            version: 0,
            blocks: (1..=3)
                .map(|id| Arc::new(Block::Paragraph(text(id, "a"))))
                .collect(),
            styles: Arc::new(Styles {
                running: vec![part("f"), part("ev"), part("odd"), part("page")],
                last_section: Section {
                    headers: sides(1, 2),
                    footers: sides(0, 0),
                    overlaps: [true; 2],
                    page_numbers: [model::Running::default(), sides(3, 3)],
                    hides_first: [false, true, false],
                    first_number: Some(2),
                    ..section()
                },
                breaks_before: [2, 3].into(),
                page_changes: [(NodeId(2), change)].into(),
                ..Styles::default()
            }),
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let pages = pages(&document, &mut fonts, &mut Cache::default());
        let lengths = |page: &Page| -> Vec<usize> {
            let boxes = page.items.iter().filter_map(|item| match item {
                Item::Box { lines, .. } => Some(lines),
                _ => None,
            });
            boxes.flatten().map(|(_, _, l)| l.range.len()).collect()
        };
        // Pages 2, 8 and 9.
        let shown: Vec<_> = pages.iter().map(lengths).collect();
        assert_eq!(shown, [vec![2, 4], vec![1], vec![4, 1]]);
    }

    #[test]
    fn merged_paragraphs_still_change_their_page() {
        let header = Document {
            version: 0,
            blocks: vec![Arc::new(Block::Paragraph(text(1, "head")))],
            styles: Arc::default(),
        };
        // Paragraph 2 was merged into the end of this one, which is on the second page.
        let mut merged = text(1, "a\na\na\na\na");
        merged.inlines.push(Inline::Opaque {
            source: 50..51,
            kind: OpaqueKind::Hidden,
        });
        let change = model::PageChange {
            hides: [true, false, false],
            ..Default::default()
        };
        let document = Document {
            version: 0,
            blocks: vec![Arc::new(Block::Paragraph(merged))],
            styles: Arc::new(Styles {
                running: vec![Arc::new(header)],
                last_section: Section {
                    headers: model::Running {
                        first: None,
                        even: Some(0),
                        odd: Some(0),
                    },
                    overlaps: [true; 2],
                    ..section()
                },
                page_changes: [(NodeId(2), change)].into(),
                page_marks: [(50, NodeId(2))].into(),
                ..Styles::default()
            }),
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let pages = pages(&document, &mut fonts, &mut Cache::default());
        let has_header = |p: &Page| p.items.iter().any(|i| matches!(i, Item::Box { .. }));
        assert_eq!(
            pages.iter().map(has_header).collect::<Vec<_>>(),
            [true, false]
        );
    }

    #[test]
    fn text_shows_the_number_of_its_page() {
        let field = |id, start: usize| {
            let mut p = text(id, "");
            p.inlines.push(Inline::Opaque {
                source: start..start + 1,
                kind: OpaqueKind::Object,
            });
            Arc::new(Block::Paragraph(p))
        };
        let mut document = Document {
            version: 0,
            blocks: vec![
                Arc::new(Block::Paragraph(text(1, "a\na\na\na"))),
                field(2, 50),
                field(3, 60),
            ],
            styles: Arc::new(Styles {
                fields: [(50, Field::Page(None)), (60, Field::PageCount)].into(),
                last_section: Section {
                    first_number: Some(99),
                    ..section()
                },
                ..Styles::default()
            }),
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let mut cache = Cache::default();
        let mut widths = |document: &Document| -> Vec<(usize, i32)> {
            let pages = pages(document, &mut fonts, &mut cache);
            let pages = pages.iter().enumerate();
            let lines = pages.flat_map(|(i, page)| page.items.iter().map(move |item| (i, item)));
            lines
                .filter_map(|(i, item)| match item {
                    Item::Line { node, line, .. } if node.0 > 1 => {
                        Some((i, line.x(line.range.end) - line.x(line.range.start)))
                    }
                    _ => None,
                })
                .collect()
        };
        // Page 100 of 2. Each digit is 500 wide.
        assert_eq!(widths(&document), [(1, 1500), (1, 500)]);
        // Without the text in front they are on page 99.
        document.blocks.remove(0);
        assert_eq!(widths(&document), [(0, 1000), (0, 500)]);
    }

    #[test]
    fn headers_are_aligned_in_their_room() {
        let top_of = |align: Option<CellAlign>| {
            let header = Document {
                version: 0,
                blocks: vec![Arc::new(Block::Paragraph(text(1, "a")))],
                styles: Arc::default(),
            };
            let document = Document {
                version: 0,
                blocks: vec![Arc::new(Block::Paragraph(text(1, "a")))],
                styles: Arc::new(Styles {
                    running: vec![Arc::new(header)],
                    running_aligns: align.map(|align| (0, align)).into_iter().collect(),
                    last_section: Section {
                        height: 5000,
                        header: 50,
                        top: 1050,
                        headers: model::Running {
                            first: None,
                            even: Some(0),
                            odd: Some(0),
                        },
                        overlaps: [true; 2],
                        ..section()
                    },
                    ..Styles::default()
                }),
            };
            let mut fonts = Fonts::new(fontdb::Database::new());
            let pages = pages(&document, &mut fonts, &mut Cache::default());
            let Item::Box { lines, .. } = &pages[0].items[0] else {
                panic!("no header");
            };
            lines[0].1
        };
        // The room goes from 250 to 5250 and the line is 1300 high.
        assert_eq!(top_of(None), 250);
        assert_eq!(top_of(Some(CellAlign::Top)), 250);
        assert_eq!(top_of(Some(CellAlign::Center)), 2100);
        assert_eq!(top_of(Some(CellAlign::Bottom)), 3950);
    }

    #[test]
    fn headers_take_room_and_show_the_page() {
        let mark = |at, kind| Inline::Opaque {
            source: at..at + 1,
            kind,
        };
        let mut numbered = text(1, "1");
        numbered.inlines.insert(0, mark(5, OpaqueKind::Open));
        numbered.inlines.push(mark(7, OpaqueKind::Close));
        let part = |p, fields| {
            Arc::new(Document {
                version: 0,
                blocks: vec![Arc::new(Block::Paragraph(p))],
                styles: Arc::new(Styles {
                    fields,
                    ..Styles::default()
                }),
            })
        };
        let document = Document {
            version: 0,
            blocks: (1..=5)
                .map(|id| Arc::new(Block::Paragraph(text(id, "a"))))
                .collect(),
            styles: Arc::new(Styles {
                running: vec![
                    part(text(1, "a\na"), [].into()),
                    part(numbered, [(5, Field::Page(None))].into()),
                ],
                last_section: Section {
                    header: 50,
                    headers: model::Running {
                        first: Some(0),
                        even: Some(1),
                        odd: None,
                    },
                    has_first: true,
                    first_number: Some(9),
                    ..section()
                },
                ..Styles::default()
            }),
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let pages = pages(&document, &mut fonts, &mut Cache::default());
        let body = |page: &Page| -> Vec<_> {
            let lines = page.items.iter().filter_map(|item| match item {
                Item::Line { node, y, .. } => Some((node.0, *y)),
                _ => None,
            });
            lines.collect()
        };
        // The first header has two lines, so fewer lines of the text fit below it.
        assert_eq!(body(&pages[0]), [(1, 2850), (2, 4150)]);
        assert_eq!(body(&pages[1]), [(3, 1550), (4, 2850), (5, 4150)]);
        let Item::Box { lines, .. } = &pages[1].items[0] else {
            panic!("no header");
        };
        // Page 10.
        assert_eq!((lines[0].0, lines[0].1), (1000, 250));
        assert_eq!(lines[0].2.range, 0..2);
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
    fn pictures_float_over_or_between_lines() {
        use model::Float;
        let place = |x, y, wrap| {
            let mut p = text(1, "a\na\na");
            p.inlines.push(Inline::Opaque {
                source: 5..6,
                kind: OpaqueKind::Object,
            });
            let image = Image {
                id: 5,
                shape: None,
                width: 100,
                height: 200,
                crop: [0; 4],
                room: [0; 4],
                contour: Vec::new(),
                float: Some(Float { x, y, wrap }),
                data: Arc::from([]),
            };
            let document = Document {
                version: 0,
                blocks: vec![Arc::new(Block::Paragraph(p))],
                styles: Arc::new(Styles {
                    images: [(5, Arc::new(image))].into(),
                    last_section: Section {
                        width: 2000,
                        height: 3000,
                        left: 200,
                        right: 400,
                        top: 100,
                        bottom: 100,
                        ..section()
                    },
                    ..Styles::default()
                }),
            };
            let mut fonts = Fonts::new(fontdb::Database::new());
            let pages = pages(&document, &mut fonts, &mut Cache::default());
            let items = &pages[0].items;
            let at = items.iter().position(|i| matches!(i, Item::Picture { .. }));
            let at = at.unwrap();
            let Item::Picture { x, y, .. } = items[at] else {
                unreachable!();
            };
            let tops = items.iter().filter_map(|item| match item {
                Item::Line { y, .. } => Some(*y),
                _ => None,
            });
            (at, (x, y), tops.collect::<Vec<_>>())
        };
        let (page, margins, own) = (Origin::Page, Origin::Margins, Origin::Paragraph);
        // Lines are 1300 high and start at 500.
        let lines = vec![500, 1800, 3100];
        assert_eq!(
            place((page, Spot::End), (margins, Spot::Center), Wrap::Behind),
            (0, (9500, 7000), lines.clone())
        );
        let offset = (own, Spot::Offset(-20));
        assert_eq!(
            place((margins, Spot::End), offset, Wrap::InFront),
            (3, (7500, 400), lines)
        );
        // The second line would reach into the picture, which starts 1500 below the first.
        let offset = (own, Spot::Offset(300));
        assert_eq!(
            place((own, Spot::Center), offset, Wrap::Below(0, 20)),
            (1, (1000 + 3250, 2000), vec![500, 3100, 4400])
        );
    }

    #[test]
    fn word_leaves_the_larger_space_between_paragraphs() {
        let second = |before, profile, adds_spaces| {
            let mut first = text(1, "a");
            first.format.space_after = Some(50);
            let mut next = text(2, "b");
            next.format.space_before = Some(before);
            let styles = Styles {
                profile,
                adds_spaces,
                ..Styles::default()
            };
            let blocks = vec![Block::Paragraph(first), Block::Paragraph(next)];
            lines(blocks, styles)[0][1].1
        };
        // The first line starts at 500 and is 1300 high in Word and 1000 in Hangul.
        assert_eq!(second(20, Profile::Word, false), 1800 + 250);
        assert_eq!(second(80, Profile::Word, false), 1800 + 400);
        assert_eq!(second(80, Profile::Word, true), 1800 + 650);
        assert_eq!(second(80, Profile::Hwp, false), 1500 + 650);
    }

    #[test]
    fn pictures_reach_into_the_space_after_a_paragraph() {
        let next = |space_after| {
            let mut p = text(1, "a");
            p.format.space_after = Some(space_after);
            p.inlines.push(Inline::Opaque {
                source: 5..6,
                kind: OpaqueKind::Object,
            });
            let image = Image {
                id: 5,
                shape: None,
                width: 100,
                height: 200,
                crop: [0; 4],
                room: [0; 4],
                contour: Vec::new(),
                float: Some(model::Float {
                    x: (Origin::Paragraph, Spot::Start),
                    y: (Origin::Paragraph, Spot::Offset(260)),
                    wrap: Wrap::Below(0, 0),
                }),
                data: Arc::from([]),
            };
            let styles = Styles {
                images: [(5, Arc::new(image))].into(),
                last_section: Section {
                    height: 3000,
                    ..section()
                },
                ..Styles::default()
            };
            let blocks = vec![Block::Paragraph(p), Block::Paragraph(text(2, "b"))];
            let document = Document {
                version: 0,
                blocks: blocks.into_iter().map(Arc::new).collect(),
                styles: Arc::new(styles),
            };
            let mut fonts = Fonts::new(fontdb::Database::new());
            let pages = pages(&document, &mut fonts, &mut Cache::default());
            let second = pages[0].items.iter().find_map(|item| match item {
                Item::Line { node, y, .. } if node.0 == 2 => Some(*y),
                _ => None,
            });
            second.unwrap()
        };
        // The text ends at 1800 and the picture below it at 2800.
        assert_eq!(next(100), 2800);
        assert_eq!(next(300), 1800 + 1500);
    }

    #[test]
    fn text_follows_the_contour_of_a_picture() {
        let image = Image {
            id: 5,
            shape: None,
            width: 2000,
            height: 200,
            crop: [0; 4],
            float: Some(model::Float {
                x: (Origin::Paragraph, Spot::Start),
                y: (Origin::Paragraph, Spot::Start),
                wrap: Wrap::Around([20, 40, 20, 0]),
            }),
            // The right angle is at the bottom left.
            room: [0; 4],
            contour: vec![(0, 0), (21600, 21600), (0, 21600)],
            data: Arc::from([]),
        };
        let picture = Item::Picture {
            x: 0,
            y: 500,
            image: Arc::new(image),
            text: Vec::new(),
        };
        // It is 10000 wide and 1000 high, with 200 free to the right.
        let areas = picture.areas();
        assert_eq!(areas.len(), 50);
        let sides = |a: &Area| (a.left, a.right, a.top, a.bottom);
        assert_eq!(sides(&areas[0]), (0, 400, 500, 520));
        assert_eq!(sides(&areas[49]), (0, 10200, 1480, 1500));
        assert_eq!(
            crate::room(&areas, 500, 250, 20000),
            (0, vec![(2800, 20000)])
        );
    }

    #[test]
    fn lines_on_the_next_page_leave_the_picture_behind() {
        let mut p = text(1, &"aaa ".repeat(60));
        p.format.widow_control = Some(false);
        p.inlines.push(Inline::Opaque {
            source: 5..6,
            kind: OpaqueKind::Object,
        });
        // The picture ends 50 below the third line, the last one on the page.
        let image = Image {
            id: 5,
            shape: None,
            width: 800,
            height: 790,
            crop: [0; 4],
            room: [0; 4],
            contour: Vec::new(),
            float: Some(model::Float {
                x: (Origin::Paragraph, Spot::Start),
                y: (Origin::Paragraph, Spot::Start),
                wrap: Wrap::Around([0; 4]),
            }),
            data: Arc::from([]),
        };
        let document = Document {
            version: 0,
            blocks: vec![Arc::new(Block::Paragraph(p))],
            styles: Arc::new(Styles {
                images: [(5, Arc::new(image))].into(),
                last_section: Section {
                    width: 4000,
                    height: 1000,
                    left: 200,
                    right: 200,
                    top: 100,
                    bottom: 100,
                    ..section()
                },
                ..Styles::default()
            }),
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let pages = pages(&document, &mut fonts, &mut Cache::default());
        let starts = |page: &Page| -> Vec<i32> {
            let lines = page.items.iter().filter_map(|item| match item {
                Item::Line { line, .. } => Some(line.x(line.range.start)),
                _ => None,
            });
            lines.collect()
        };
        assert_eq!(starts(&pages[0]), [4000; 3]);
        assert!(starts(&pages[1]).iter().all(|x| *x == 0));
    }

    #[test]
    fn text_above_makes_room_for_pictures_of_later_paragraphs() {
        // The first page has room for three lines. The picture is as high as the first one.
        let starts = |before: usize| {
            let first = text(1, &"aaa ".repeat(before));
            let mut second = text(2, "b");
            second.inlines.push(Inline::Opaque {
                source: 5..6,
                kind: OpaqueKind::Object,
            });
            let image = Image {
                id: 5,
                shape: None,
                width: 800,
                height: 260,
                crop: [0; 4],
                room: [0; 4],
                contour: Vec::new(),
                float: Some(model::Float {
                    x: (Origin::Margins, Spot::Start),
                    y: (Origin::Margins, Spot::Start),
                    wrap: Wrap::Around([0; 4]),
                }),
                data: Arc::from([]),
            };
            let blocks = [first, second].map(|mut p| {
                p.format.widow_control = Some(false);
                Arc::new(Block::Paragraph(p))
            });
            let document = Document {
                version: 0,
                blocks: blocks.to_vec(),
                styles: Arc::new(Styles {
                    images: [(5, Arc::new(image))].into(),
                    last_section: Section {
                        width: 4000,
                        height: 1000,
                        left: 200,
                        right: 200,
                        top: 100,
                        bottom: 100,
                        ..section()
                    },
                    ..Styles::default()
                }),
            };
            let mut fonts = Fonts::new(fontdb::Database::new());
            let pages = pages(&document, &mut fonts, &mut Cache::default());
            let lines = |page: &Page| -> Vec<(u64, i32)> {
                let lines = page.items.iter().filter_map(|item| match item {
                    Item::Line { node, line, .. } => Some((node.0, line.x(line.range.start))),
                    _ => None,
                });
                lines.collect()
            };
            pages.iter().map(lines).collect::<Vec<_>>()
        };
        assert_eq!(starts(10), [[(1, 4000), (1, 0), (2, 0)]]);
        // The picture is on the second page, so only the text there makes room.
        assert_eq!(
            starts(36),
            [vec![(1, 0); 3], vec![(1, 4000), (1, 0), (2, 0)]]
        );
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
    fn paragraphs_are_kept_together() {
        let block = |id, lines: &str, format| {
            let p = text(id, lines);
            Block::Paragraph(Paragraph { format, ..p })
        };
        let plain = ParagraphFormat::default();
        let next = ParagraphFormat {
            keep_next: Some(true),
            ..plain.clone()
        };
        let whole = ParagraphFormat {
            keep_lines: Some(true),
            ..plain.clone()
        };
        let all = |blocks| nodes(&lines(blocks, Styles::default()));
        let three = || block(1, "a\na\na", plain.clone());
        let heading = |format| {
            vec![
                three(),
                block(2, "h", format),
                block(3, "b\nb", plain.clone()),
            ]
        };
        assert_eq!(all(heading(plain.clone())), [vec![1, 1, 1, 2], vec![3, 3]]);
        assert_eq!(all(heading(next.clone())), [vec![1, 1, 1], vec![2, 3, 3]]);

        let cell = Cell {
            blocks: vec![Arc::new(block(3, "c", plain.clone()))],
            span: 1,
            continues: false,
            align: CellAlign::Top,
            margins: Default::default(),
            borders: Default::default(),
            fill: None,
        };
        let table = Block::Table(Table {
            id: NodeId(9),
            columns: vec![1000],
            rows: vec![Row {
                cells: vec![cell],
                ..Row::default()
            }],
        });
        let blocks = vec![three(), block(2, "h", next.clone()), table];
        assert_eq!(all(blocks), [vec![1, 1, 1], vec![2, 3]]);

        let long = |lines, format| vec![block(1, "a\na", plain.clone()), block(2, lines, format)];
        let four = "b\nb\nb\nb";
        assert_eq!(
            all(long(four, plain.clone())),
            [vec![1, 1, 2, 2], vec![2, 2]]
        );
        assert_eq!(all(long(four, whole.clone())), [vec![1, 1], vec![2; 4]]);
        // What needs more than a page is divided as usual.
        let five = "b\nb\nb\nb\nb";
        assert_eq!(
            all(long(five, whole.clone())),
            [vec![1, 1, 2, 2], vec![2; 3]]
        );

        let alone = ParagraphFormat {
            widow_control: Some(false),
            ..plain.clone()
        };
        let blocks = |format| vec![three(), block(2, "b\nb", format)];
        assert_eq!(all(blocks(plain.clone())), [vec![1; 3], vec![2; 2]]);
        assert_eq!(all(blocks(alone.clone())), [vec![1, 1, 1, 2], vec![2]]);
        let breaks = ParagraphFormat {
            page_break_before: Some(true),
            ..plain.clone()
        };
        let blocks = vec![block(1, "a", breaks.clone()), block(2, "b", breaks.clone())];
        assert_eq!(all(blocks), [vec![1], vec![2]]);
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
                    align: CellAlign::Top,
                    margins: Default::default(),
                    borders: Default::default(),
                    fill: None,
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

    #[test]
    fn cells_have_heights_margins_and_vertical_alignment() {
        let cell = |id, align, continues| Cell {
            blocks: vec![Arc::new(Block::Paragraph(text(id, "a")))],
            span: 1,
            continues,
            align,
            margins: model::CellMargins {
                top: 20,
                ..Default::default()
            },
            borders: Default::default(),
            fill: None,
        };
        let row = |cells, height| Row {
            cells,
            height,
            ..Row::default()
        };
        let (top, center, bottom) = (CellAlign::Top, CellAlign::Center, CellAlign::Bottom);
        let rows = vec![
            row(vec![cell(1, center, false), cell(2, bottom, false)], 400),
            row(vec![cell(3, top, true), cell(4, top, false)], 400),
        ];
        let table = |rows| {
            let columns = vec![1000, 1000];
            Block::Table(Table {
                id: NodeId(9),
                columns,
                rows,
            })
        };
        // The page starts at 500 and each row is 2000 high. A line is 1300 high with 100 above it.
        let first = 500;
        let used = 100 + 1300;
        let expected = [
            (1, first + (4000 - used) / 2 + 100),
            (2, first + 2000 - used + 100),
            (4, first + 2000 + 100),
        ];
        assert_eq!(
            lines(vec![table(rows.clone())], Styles::default()),
            [expected]
        );

        // When the second row goes on the next page, the merged cell keeps its text in the first.
        let before = Block::Paragraph(text(5, "b\nb"));
        let pages = lines(vec![before, table(rows)], Styles::default());
        assert_eq!(nodes(&pages), [vec![5, 5, 1, 2], vec![4]]);
        let start = first + 2600;
        assert_eq!(pages[0][2].1, start + (2000 - used) / 2 + 100);
    }

    #[test]
    fn wide_borders_move_text_except_in_hangul() {
        let row = |id, above, below| {
            let border = |width| Some(Border { width, color: 0 });
            let cell = Cell {
                blocks: vec![Arc::new(Block::Paragraph(text(id, "a")))],
                span: 1,
                continues: false,
                align: CellAlign::Top,
                margins: Default::default(),
                borders: model::CellBorders {
                    top: border(above),
                    bottom: border(below),
                    left: None,
                    right: None,
                },
                fill: None,
            };
            Row {
                cells: vec![cell],
                ..Row::default()
            }
        };
        let place = |profile| {
            let table = Table {
                id: NodeId(9),
                columns: vec![1000],
                rows: vec![row(1, 100, 300), row(2, 300, 100)],
            };
            let blocks = vec![Block::Table(table), Block::Paragraph(text(3, "b"))];
            let styles = Styles {
                profile,
                ..Styles::default()
            };
            lines(blocks, styles)
        };
        // Lines are 1300 high in Word and 1000 in Hangul.
        assert_eq!(place(Profile::Word), [[(1, 600), (2, 2200), (3, 3600)]]);
        assert_eq!(place(Profile::Hwp), [[(1, 500), (2, 1500), (3, 2500)]]);
    }

    #[test]
    fn cells_share_borders_and_stand_on_their_fill() {
        let border = |width| Some(Border { width, color: 0 });
        let cell = |id, continues, borders, fill| Cell {
            blocks: vec![Arc::new(Block::Paragraph(text(id, "a")))],
            span: 1,
            continues,
            align: CellAlign::Top,
            margins: Default::default(),
            borders,
            fill,
        };
        let sides = |right, left, bottom| model::CellBorders {
            top: None,
            right,
            bottom,
            left,
        };
        let row = |cells| Row {
            cells,
            ..Row::default()
        };
        let none = sides(None, None, None);
        let table = Table {
            id: NodeId(9),
            columns: vec![1000, 1000],
            rows: vec![
                row(vec![
                    cell(1, false, sides(border(50), None, border(50)), Some(0xFF)),
                    cell(2, false, sides(None, border(100), border(50)), None),
                ]),
                row(vec![
                    cell(3, true, none, Some(0xFF)),
                    cell(4, false, none, None),
                ]),
            ],
        };
        // The merged cell on the left has no line through it.
        assert_eq!(horizontal(&table, 1, 2), [None, border(50)]);
        let mut fonts = Fonts::new(fontdb::Database::new());
        let rows = rows(
            &table,
            &Styles::default(),
            10000,
            false,
            &mut fonts,
            &mut Cache::default(),
        );
        assert_eq!(
            (rows[0].cells[0].right, rows[0].cells[1].left),
            (border(100), border(100))
        );

        let document = Document {
            version: 0,
            blocks: vec![Arc::new(Block::Table(table))],
            styles: Arc::default(),
        };
        let page = &pages(&document, &mut fonts, &mut Cache::default())[0];
        let is_fill = |i: &Item| matches!(i, Item::Rule { color: 0xFF, .. });
        let fills: Vec<_> = page.items.iter().map(is_fill).collect();
        assert_eq!(fills.iter().filter(|f| **f).count(), 2);
        assert!(fills[0] && fills[1]);
    }
}
