//! Shows the laid out pages as tiles, with the caret and the selection drawn over them.
//!
//! Layout and tiles are made in the background. An edit shows up once the new layout and its
//! visible tiles are ready, so the old page stays on screen until then.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{Arc, Mutex},
};

use gpui::{
    AnyElement, Bounds, ContentMask, Context, Corners, IntoElement, ListAlignment, ListOffset,
    ListState, Pixels, Point, RenderImage, Window, canvas, div, fill, outline, point, prelude::*,
    px, rgb, rgba, size,
};
use layout::{
    Line,
    pages::{Cache, Item},
};
use model::NodeId;
use raster::cache::TileKey;

use super::{
    ACCENT, DocumentView, MUTED, SURFACE, TEXT,
    editing::{Marks, Offsets, SELECTION, Shown},
    placed::{PlacedLines, part, pixels},
    sheets::{Engine, MAX_TILES, Sheet},
};

/// Room between two pages.
const GAP: Pixels = px(16.);
/// Room kept between the caret and the edge of the window when scrolling to it.
const MARGIN: Pixels = px(24.);
/// Tiles drawn at once, few enough that newly visible ones do not wait long.
const BATCH: usize = 32;
const SUGGESTED: u32 = 0x7c3aed1a;

pub(super) struct Pages {
    document: u64,
    pub list: ListState,
    engine: Engine,
    cache: Arc<Mutex<Cache>>,
    sheets: Arc<Vec<Sheet>>,
    /// How the text that was laid out differs from the document.
    offsets: HashMap<NodeId, Offsets>,
    suggested: HashMap<NodeId, Range<usize>>,
    /// Pages drawn in the last frame and their top left corners.
    pub on_screen: Vec<(usize, Point<Pixels>)>,
    pub dpi: f32,
    marks: Marks,
    laying_out: bool,
    /// The document changed since the last layout was started.
    pub outdated: bool,
    drawing: bool,
    /// Scroll to the caret once the layout is up to date.
    reveal: bool,
}

impl Pages {
    pub fn new(document: u64, engine: Engine) -> Self {
        Self {
            document,
            list: ListState::new(0, ListAlignment::Top, px(600.)),
            engine,
            cache: Arc::default(),
            sheets: Arc::default(),
            offsets: HashMap::new(),
            suggested: HashMap::new(),
            on_screen: Vec::new(),
            dpi: 96.,
            marks: Marks::default(),
            laying_out: false,
            outdated: false,
            drawing: false,
            reveal: false,
        }
    }

    fn is_current(&self) -> bool {
        !self.laying_out && !self.outdated
    }

    pub fn offsets(&self, node: NodeId) -> Offsets {
        self.offsets.get(&node).cloned().unwrap_or_default()
    }

    fn page_size(&self, i: usize) -> gpui::Size<Pixels> {
        let page = self.sheets.get(i).map(|s| &s.page);
        page.map_or(gpui::Size::default(), |p| {
            size(pixels(p.width), pixels(p.height))
        })
    }

    /// Lines of the pages in `places`, each page starting at the given point.
    fn lines<'a>(
        &'a self,
        places: impl Iterator<Item = (usize, Point<Pixels>)> + 'a,
    ) -> impl Iterator<Item = (usize, NodeId, Point<Pixels>, &'a Arc<Line>)> {
        places
            .filter_map(|(i, origin)| Some((i, origin, self.sheets.get(i)?)))
            .flat_map(|(i, origin, sheet)| {
                sheet.page.items.iter().filter_map(move |item| match item {
                    Item::Line { node, x, y, line } => {
                        let at = origin + point(pixels(*x), pixels(*y));
                        Some((i, *node, at, line))
                    }
                    Item::Rule { .. } => None,
                })
            })
    }

    fn visible_lines(&self) -> impl Iterator<Item = (NodeId, Point<Pixels>, &Arc<Line>)> {
        let lines = self.lines(self.on_screen.iter().copied());
        lines.map(|(_, node, at, line)| (node, at, line))
    }

    /// The lines of a paragraph on the pages that are on screen, in window coordinates.
    pub fn visible(&self, node: NodeId) -> PlacedLines {
        let mut placed = PlacedLines::default();
        for (n, at, line) in self.visible_lines() {
            if n == node {
                placed.push(at, line.clone());
            }
        }
        placed
    }

    /// All lines of a paragraph. Only their horizontal places are comparable between pages.
    pub fn all(&self, node: NodeId) -> PlacedLines {
        let mut placed = PlacedLines::default();
        let places = (0..self.sheets.len()).map(|i| (i, Point::default()));
        for (_, n, at, line) in self.lines(places) {
            if n == node {
                placed.push(at, line.clone());
            }
        }
        placed
    }

    /// The text on screen that is closest to `position`.
    // shortcut: a click below the text of a short cell may land in the cell beside it, keep the cell areas in the page when that bothers users
    pub fn hit(&self, position: Point<Pixels>) -> Option<(NodeId, usize)> {
        let outside = |at: Pixels, from: Pixels, to: Pixels| (from - at).max(at - to).max(px(0.));
        let (node, at, line) = self.visible_lines().min_by_key(|(_, at, line)| {
            let left = at.x + pixels(line.x(line.range.start));
            let right = at.x + pixels(line.x(line.range.end));
            (
                outside(position.y, at.y, at.y + pixels(line.height)),
                outside(position.x, left, right),
            )
        })?;
        let mut placed = PlacedLines::default();
        placed.push(at, line.clone());
        let index = placed.index_at(position);
        Some((node, self.offsets(node).paragraph(index)))
    }

    /// The caret, when it is on screen.
    pub fn caret(&self) -> Option<Bounds<Pixels>> {
        let (node, index) = self.marks.caret?;
        self.visible(node).caret(index)
    }

    fn parts(&self, ranges: &HashMap<NodeId, Range<usize>>) -> Vec<Bounds<Pixels>> {
        if ranges.is_empty() {
            return Vec::new();
        }
        self.visible_lines()
            .filter_map(|(node, at, line)| part(at, line, ranges.get(&node)?))
            .collect()
    }

    /// The selected lines that are on screen.
    pub fn selection(&self) -> Vec<Bounds<Pixels>> {
        self.parts(&self.marks.selected)
    }

    /// The tiles on screen and up to `screens` window heights above and below it.
    fn tiles(&self, screens: f32) -> Vec<TileKey> {
        let view = self.list.viewport_bounds();
        let reach = view.size.height * screens;
        let (top, bottom) = (view.top() - reach, view.bottom() + reach);
        let mut tiles = Vec::new();
        let Some(&(first, origin)) = self.on_screen.first() else {
            return tiles;
        };
        let mut y = origin.y;
        for i in first..self.sheets.len() {
            if y >= bottom {
                break;
            }
            tiles.extend(self.page_tiles(i, top - y..bottom - y));
            y += self.page_size(i).height + GAP;
        }
        let mut y = origin.y;
        for i in (0..first.min(self.sheets.len())).rev() {
            let height = self.page_size(i).height;
            y -= height + GAP;
            if y + height <= top {
                break;
            }
            tiles.extend(self.page_tiles(i, top - y..bottom - y));
        }
        tiles
    }

    /// `rows` counts from the top of the page.
    fn page_tiles(&self, i: usize, rows: Range<Pixels>) -> Vec<TileKey> {
        let scale = self.dpi / 96.;
        let rows = f32::from(rows.start) * scale..f32::from(rows.end) * scale;
        let sheet = self.sheets.get(i);
        sheet.map_or(Vec::new(), |s| s.tiles(self.document, i, self.dpi, rows))
    }

    fn keep(&self, tiles: Vec<(TileKey, Arc<RenderImage>)>, cx: &mut Context<DocumentView>) {
        for image in self.engine.keep(tiles) {
            cx.drop_image(image, None);
        }
    }

    /// Scrolls just as far as it takes to show the caret.
    // shortcut: does not scroll sideways, do so when pages can be zoomed
    fn scroll_to_caret(&mut self) {
        let view = self.list.viewport_bounds();
        if !self.is_current() || !self.reveal || view.size.height <= px(0.) {
            return;
        }
        self.reveal = false;
        let Some((node, index)) = self.marks.caret else {
            return;
        };
        let places = (0..self.sheets.len()).map(|i| (i, Point::default()));
        let mut last = None;
        let mut found = None;
        for (i, n, at, line) in self.lines(places) {
            let start = line.range.start;
            // Header rows are repeated, and the first copy counts.
            if n != node || last.is_some_and(|last| start <= last) {
                continue;
            }
            last = Some(start);
            if start <= index {
                let top = GAP / 2. + at.y;
                found = Some((i, top, top + pixels(line.height)));
            }
        }
        let Some((mut item_ix, top, bottom)) = found else {
            return;
        };
        let drawn = self.on_screen.iter().find(|(i, _)| *i == item_ix);
        let is_above = match drawn {
            Some((_, origin)) => {
                let start = origin.y - GAP / 2.;
                if start + top >= view.top() && start + bottom <= view.bottom() {
                    return;
                }
                start + top < view.top()
            }
            None => self.on_screen.first().is_some_and(|(i, _)| item_ix < *i),
        };
        let mut offset = if is_above {
            top - MARGIN
        } else {
            bottom + MARGIN - view.size.height
        };
        while offset < px(0.) && item_ix > 0 {
            item_ix -= 1;
            offset += self.page_size(item_ix).height + GAP;
        }
        self.list.scroll_to(ListOffset {
            item_ix,
            offset_in_item: offset.max(px(0.)),
        });
    }
}

impl DocumentView {
    /// Lays out what is shown now and puts it on screen when it is ready.
    pub(super) fn lay_out(&mut self, cx: &mut Context<Self>) {
        if self.pages.laying_out {
            self.pages.outdated = true;
            return;
        }
        self.pages.laying_out = true;
        self.pages.outdated = false;
        let Shown {
            document,
            offsets,
            suggested,
        } = self.shown();
        let visible = self.pages.tiles(0.);
        let (engine, cache) = (self.pages.engine.clone(), self.pages.cache.clone());
        let job = cx.background_spawn(async move {
            let sheets = engine.lay_out(&document, &cache);
            let changed = visible.into_iter().filter_map(|key| {
                let content = sheets.get(key.page)?.content;
                (content != key.content).then_some(TileKey { content, ..key })
            });
            let tiles = engine.draw(&sheets, &changed.collect::<Vec<_>>());
            (sheets, tiles)
        });
        cx.spawn(async move |this, cx| {
            let (sheets, tiles) = job.await;
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                this.pages.keep(tiles, cx);
                this.pages.offsets = offsets;
                this.pages.suggested = suggested;
                this.take_sheets(sheets, cx);
            });
        })
        .detach();
    }

    fn take_sheets(&mut self, sheets: Vec<Sheet>, cx: &mut Context<Self>) {
        let pages = &mut self.pages;
        let old = std::mem::replace(&mut pages.sheets, Arc::new(sheets));
        let new = &pages.sheets;
        let size = |s: &Sheet| (s.page.width, s.page.height);
        let same = old.iter().zip(&**new);
        let same = same.take_while(|(a, b)| size(a) == size(b)).count();
        if old.is_empty() {
            // Splicing would move the start of the empty list behind the new pages.
            pages.list.reset(new.len());
        } else if same < old.len().max(new.len()) {
            pages.list.splice(same..old.len(), new.len() - same);
        }
        pages.laying_out = false;
        if pages.outdated {
            self.lay_out(cx);
        } else {
            self.update_marks();
            self.pages.scroll_to_caret();
        }
        cx.notify();
    }

    /// Takes over the caret and the selection, unless the text they are in is not laid out yet.
    pub(super) fn update_marks(&mut self) {
        if self.pages.is_current() {
            self.pages.marks = self.marks(&self.pages.offsets);
        }
    }

    pub(super) fn reveal_caret(&mut self) {
        self.pages.reveal = true;
        self.pages.scroll_to_caret();
    }

    /// Draws the tiles that are missing on screen, then those around it.
    fn draw_tiles(&mut self, cx: &mut Context<Self>) {
        let pages = &mut self.pages;
        if pages.drawing {
            return;
        }
        let mut seen = HashSet::new();
        let mut keys = pages.tiles(0.);
        keys.extend(pages.tiles(2.));
        keys.retain(|key| seen.insert(*key));
        // Asking for more than fits would drop and draw the same tiles forever.
        keys.truncate(MAX_TILES / 2);
        let mut missing = pages.engine.missing(keys);
        missing.truncate(BATCH);
        if missing.is_empty() {
            return;
        }
        pages.drawing = true;
        let (engine, sheets) = (pages.engine.clone(), pages.sheets.clone());
        let job = cx.background_spawn(async move { engine.draw(&sheets, &missing) });
        cx.spawn(async move |this, cx| {
            let tiles = job.await;
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                this.pages.drawing = false;
                this.pages.keep(tiles, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn page(&self, i: usize, cx: &Context<Self>) -> AnyElement {
        let page = self.pages.page_size(i);
        let view = cx.entity();
        let drawn = view.clone();
        let sheet = canvas(
            move |bounds, window, cx| {
                // Tiles are sharp only on whole pixels of the screen.
                let scale = window.scale_factor();
                let whole = |v: Pixels| px((f32::from(v) * scale).round() / scale);
                let origin = point(whole(bounds.origin.x), whole(bounds.origin.y));
                view.update(cx, |this, _| this.pages.on_screen.push((i, origin)));
                Bounds::new(origin, page)
            },
            move |_, bounds, window, cx| {
                window.paint_quad(fill(bounds, rgb(SURFACE)));
                let pages = &drawn.read(cx).pages;
                let view = pages.list.viewport_bounds();
                let keys =
                    pages.page_tiles(i, view.top() - bounds.top()..view.bottom() - bounds.top());
                let tiles = pages.engine.images(&keys);
                let side = px(raster::TILE as f32 * 96. / pages.dpi);
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for (key, image) in tiles {
                        let at = point(side * key.column as f32, side * key.row as f32);
                        let area = Bounds::new(bounds.origin + at, size(side, side));
                        // Without room on the graphics card the page stays white there.
                        let _ = window.paint_image(area, area, Corners::default(), image, 0, false);
                    }
                });
            },
        );
        div()
            .w_full()
            .h(page.height + GAP)
            .py(GAP / 2.)
            .flex()
            .justify_center()
            .child(
                div()
                    .flex_none()
                    .w(page.width)
                    .h(page.height)
                    .cursor_text()
                    .child(sheet.size_full()),
            )
            .into_any_element()
    }

    /// Everything drawn over the pages. Has to come after them, as they tell where they are.
    pub(super) fn overlay(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        let focus = self.focus.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window: &mut Window, cx| {
                let pages = &view.read(cx).pages;
                let boxes: Vec<_> = pages
                    .on_screen
                    .iter()
                    .filter_map(|(i, origin)| Some((*origin, pages.sheets.get(*i)?)))
                    .flat_map(|(origin, sheet)| {
                        sheet.objects.iter().map(move |(x, y, w, h)| {
                            let at = origin + point(pixels(*x), pixels(*y));
                            Bounds::new(at, size(pixels(*w), pixels(*h)))
                        })
                    })
                    .collect();
                let suggested = pages.parts(&pages.suggested);
                let selection = pages.selection();
                // The selection is also drawn without focus: the format bar acts on it while it
                // has the focus.
                let caret = pages.caret().filter(|_| focus.is_focused(window));
                let color = if pages.marks.is_composing {
                    ACCENT
                } else {
                    TEXT
                };
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for area in boxes {
                        window.paint_quad(outline(area, rgb(MUTED), Default::default()));
                    }
                    for area in suggested {
                        window.paint_quad(fill(area, rgba(SUGGESTED)));
                    }
                    for area in selection {
                        window.paint_quad(fill(area, rgba(SELECTION)));
                    }
                    if let Some(area) = caret {
                        window.paint_quad(fill(area, rgb(color)));
                    }
                });
                view.update(cx, |this, cx| this.draw_tiles(cx));
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    /// Whether every tile on screen has been drawn.
    #[cfg(test)]
    pub(super) fn is_drawn(&self) -> bool {
        let tiles = self.pages.tiles(0.);
        !tiles.is_empty() && self.pages.engine.missing(tiles).is_empty()
    }
}
