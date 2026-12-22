//! Window content for a PDF: its pages as tiles, with selecting, copying and searching text.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use codec_pdf::{Area, Pdf, PdfError, Text};
use gpui::{
    AnyElement, Bounds, ClickEvent, ClipboardItem, ContentMask, Context, Corners,
    ElementInputHandler, EntityInputHandler, FocusHandle, IntoElement, ListAlignment, ListOffset,
    ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render,
    RenderImage, Role, SharedString, Size, UTF16Selection, Window, canvas, div, fill, list, point,
    prelude::*, px, rgb, rgba, size,
};
use image::{Frame, RgbaImage};
use raster::{TILE, cache::TileKey};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    Backspace, CloseFind, CopyText, Down, Find, FindNext, FindPrevious, FocusNext, FocusPrevious,
    LineEnd, LineStart, PageDown, PageUp, SelectAll, Up,
    document_view::{
        ACCENT, CANVAS, LINE, MUTED, SURFACE, TEXT, button,
        editing::{SELECTION, from_utf16, past_edge, to_utf16},
        sheets::{Engine, MAX_TILES},
    },
};

const GAP: Pixels = px(16.);
/// Window pixels per point.
const SCALE: f32 = 96. / 72.;
/// Few, as pages with large images take long and newly visible tiles have to wait.
const BATCH: usize = 8;
const FOUND: u32 = 0xffd40066;
const CURRENT: u32 = 0xff8c0099;

/// A place between two characters: the page and how many characters are before it.
type Place = (usize, usize);

/// Tiles of PDFs and workbooks share a cache with those of documents, whose ids count up from 1.
pub(crate) fn next_id() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(1 << 63);
    LAST.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
struct Search {
    query: String,
    /// The part of the query that the input method is still composing.
    marked: Option<Range<usize>>,
    /// In reading order.
    found: Vec<(usize, Range<usize>)>,
    current: Option<usize>,
}

pub struct PdfView {
    pdf: Arc<Pdf>,
    id: u64,
    engine: Engine,
    list: ListState,
    /// Pages drawn in the last frame and their top left corners.
    on_screen: Vec<(usize, Point<Pixels>)>,
    dpi: f32,
    drawing: bool,
    reading: bool,
    texts: HashMap<usize, Arc<Text>>,
    /// Pages that cannot be drawn, which are not tried again.
    failed: HashSet<usize>,
    /// Where selecting began and where it is now.
    selection: Option<(Place, Place)>,
    selecting: bool,
    search: Option<Search>,
    message: Option<SharedString>,
    focus: FocusHandle,
    search_focus: FocusHandle,
}

impl PdfView {
    pub fn new(pdf: Pdf, name: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_window_title(name);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // The search field takes the focus with it when it closes.
        cx.on_focus_lost(window, |this, window, cx| window.focus(&this.focus, cx))
            .detach();
        Self {
            list: ListState::new(pdf.sizes().len(), ListAlignment::Top, px(600.)),
            pdf: Arc::new(pdf),
            id: next_id(),
            engine: cx.default_global::<Engine>().clone(),
            on_screen: Vec::new(),
            dpi: 96.,
            drawing: false,
            reading: false,
            texts: HashMap::new(),
            failed: HashSet::new(),
            selection: None,
            selecting: false,
            search: None,
            message: None,
            focus,
            search_focus: cx.focus_handle(),
        }
    }

    fn page_size(&self, page: usize) -> Size<Pixels> {
        let (width, height) = self.pdf.sizes().get(page).copied().unwrap_or_default();
        size(px(width * SCALE), px(height * SCALE))
    }

    /// `rows` counts from the top of the page.
    fn page_tiles(&self, page: usize, rows: Range<Pixels>) -> Vec<TileKey> {
        let scale = self.dpi / 96.;
        let (width, height) = self.pdf.pixels(page, self.dpi);
        let first = (f32::from(rows.start) * scale).max(0.) as u32 / TILE;
        let last = (f32::from(rows.end) * scale).max(0.).ceil() as u32;
        let last = last.min(height).div_ceil(TILE);
        let key = |column, row| TileKey {
            document: self.id,
            page,
            content: 0,
            dpi: self.dpi.to_bits(),
            column,
            row,
        };
        (first..last)
            .flat_map(|row| (0..width.div_ceil(TILE)).map(move |column| key(column, row)))
            .collect()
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
        for page in first..self.pdf.sizes().len() {
            if y >= bottom {
                break;
            }
            tiles.extend(self.page_tiles(page, top - y..bottom - y));
            y += self.page_size(page).height + GAP;
        }
        let mut y = origin.y;
        for page in (0..first).rev() {
            let height = self.page_size(page).height;
            y -= height + GAP;
            if y + height <= top {
                break;
            }
            tiles.extend(self.page_tiles(page, top - y..bottom - y));
        }
        tiles
    }

    /// Draws the tiles that are missing on screen, then those around it.
    fn draw_tiles(&mut self, cx: &mut Context<Self>) {
        if self.drawing {
            return;
        }
        let mut seen = HashSet::new();
        let mut keys = self.tiles(0.);
        keys.extend(self.tiles(2.));
        keys.retain(|key| !self.failed.contains(&key.page) && seen.insert(*key));
        // Asking for more than fits would drop and draw the same tiles forever.
        keys.truncate(MAX_TILES / 2);
        let mut missing = self.engine.missing(keys);
        missing.truncate(BATCH);
        if missing.is_empty() {
            return;
        }
        self.drawing = true;
        let pdf = self.pdf.clone();
        let job = cx.background_spawn(async move {
            let draw = |key: TileKey| {
                let corner = (key.column * TILE, key.row * TILE);
                let tile = pdf.tile(key.page, f32::from_bits(key.dpi), corner, TILE);
                (key, tile)
            };
            missing.into_iter().map(draw).collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let drawn = job.await;
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                this.drawing = false;
                this.keep(drawn, cx);
                // Goes on without waiting for a frame, as windows in the background get few.
                this.draw_tiles(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn keep(&mut self, drawn: Vec<(TileKey, Result<Vec<u8>, PdfError>)>, cx: &mut Context<Self>) {
        let mut tiles = Vec::new();
        for (key, tile) in drawn {
            let image = tile.map(|data| RgbaImage::from_raw(TILE, TILE, data));
            match image {
                Ok(Some(image)) => {
                    let image = RenderImage::new(vec![Frame::new(image)]);
                    tiles.push((key, Arc::new(image)));
                }
                failed => {
                    let why = failed.err().map_or(String::new(), |e| format!(": {e}"));
                    self.failed.insert(key.page);
                    self.message = Some(format!("Cannot show page {}{why}", key.page + 1).into());
                }
            }
        }
        for image in self.engine.keep(tiles) {
            cx.drop_image(image, None);
        }
    }

    /// Reads the text of the pages on screen, and of all pages while searching.
    fn read_texts(&mut self, cx: &mut Context<Self>) {
        if self.reading {
            return;
        }
        let is_searching = self.search.as_ref().is_some_and(|s| !s.query.is_empty());
        let others = if is_searching {
            0..self.pdf.sizes().len()
        } else {
            0..0
        };
        let on_screen = self.on_screen.iter().map(|(page, _)| *page);
        let mut wanted = on_screen
            .chain(others)
            .filter(|page| !self.texts.contains_key(page));
        let Some(page) = wanted.next() else {
            return;
        };
        self.reading = true;
        let pdf = self.pdf.clone();
        let job = cx.background_spawn(async move { pdf.text(page) });
        cx.spawn(async move |this, cx| {
            let text = job.await;
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                this.reading = false;
                if let Err(e) = &text {
                    let message = format!("Cannot read the text of page {}: {e}", page + 1);
                    this.message = Some(message.into());
                }
                // Kept empty after an error, so it is not read again.
                let text = Arc::new(text.unwrap_or_default());
                this.texts.insert(page, text.clone());
                this.search_page(page, &text);
                this.read_texts(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn search_page(&mut self, page: usize, text: &Text) {
        let Some(search) = &mut self.search else {
            return;
        };
        let at = search.found.partition_point(|(p, _)| *p < page);
        let new: Vec<_> = text
            .find(&search.query)
            .into_iter()
            .map(|r| (page, r))
            .collect();
        if let Some(current) = &mut search.current
            && *current >= at
        {
            *current += new.len();
        }
        search.found.splice(at..at, new);
        if search.current.is_none() {
            self.go_to_first();
        }
    }

    /// Goes to the first match on or after the first page on screen.
    fn go_to_first(&mut self) {
        let from = self.on_screen.first().map_or(0, |(page, _)| *page);
        let Some(search) = &mut self.search else {
            return;
        };
        let current = search.found.iter().position(|(page, _)| *page >= from);
        search.current = current;
        self.reveal_match();
    }

    fn set_query(&mut self, query: String, marked: Option<Range<usize>>, cx: &mut Context<Self>) {
        let search = self.search.get_or_insert_default();
        search.marked = marked;
        if search.query != query {
            search.query = query;
            search.current = None;
            let mut found = Vec::new();
            for page in 0..self.pdf.sizes().len() {
                if let Some(text) = self.texts.get(&page) {
                    found.extend(text.find(&search.query).into_iter().map(|r| (page, r)));
                }
            }
            search.found = found;
            self.go_to_first();
        }
        cx.notify();
    }

    fn step_match(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(search) = &mut self.search else {
            return;
        };
        let count = search.found.len();
        if count == 0 {
            return;
        }
        search.current = Some(match (search.current, forward) {
            (Some(i), true) => (i + 1) % count,
            (Some(i), false) => (i + count - 1) % count,
            // All matches are above the page on screen.
            (None, true) => 0,
            (None, false) => count - 1,
        });
        self.reveal_match();
        cx.notify();
    }

    fn reveal_match(&mut self) {
        let search = self.search.as_ref();
        let current = search.and_then(|s| s.found.get(s.current?));
        let Some((page, range)) = current.cloned() else {
            return;
        };
        let Some(area) = self.areas(page, &range).first().copied() else {
            return;
        };
        let view = self.list.viewport_bounds();
        let drawn = self.on_screen.iter().find(|(p, _)| *p == page);
        if let Some((_, origin)) = drawn {
            let shown = area + *origin;
            if shown.top() >= view.top() && shown.bottom() <= view.bottom() {
                return;
            }
        }
        let offset = GAP / 2. + area.top() - view.size.height / 3.;
        self.list.scroll_to(ListOffset {
            item_ix: page,
            offset_in_item: offset.max(px(0.)),
        });
    }

    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.get_or_insert_default();
        window.focus(&self.search_focus, cx);
        cx.notify();
    }

    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Areas of a range in pixels from the top left corner of the page.
    fn areas(&self, page: usize, range: &Range<usize>) -> Vec<Bounds<Pixels>> {
        let text = self.texts.get(&page);
        let areas = text.map_or(Vec::new(), |text| text.areas(range));
        let bounds = |a: Area| {
            Bounds::from_corners(
                point(px(a.left * SCALE), px(a.top * SCALE)),
                point(px(a.right * SCALE), px(a.bottom * SCALE)),
            )
        };
        areas.into_iter().map(bounds).collect()
    }

    /// The place in the text on screen that is closest to `position`.
    fn hit(&self, position: Point<Pixels>) -> Option<Place> {
        let pages = self.on_screen.iter().filter_map(|(page, origin)| {
            let text = self.texts.get(page)?;
            let bottom = origin.y + self.page_size(*page).height;
            let away = (origin.y - position.y).max(position.y - bottom).max(px(0.));
            let at = position - *origin;
            let index = text.at(f32::from(at.x) / SCALE, f32::from(at.y) / SCALE)?;
            Some((away, (*page, index)))
        });
        pages.min_by_key(|(away, _)| *away).map(|(_, place)| place)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let hit = self.hit(event.position);
        self.selection = match (self.selection, hit) {
            (Some((start, _)), Some(end)) if event.modifiers.shift => Some((start, end)),
            (_, hit) => hit.map(|at| (at, at)),
        };
        self.selecting = self.selection.is_some();
        cx.notify();
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let view = self.list.viewport_bounds();
        let y = position.y.min(view.bottom() - px(1.)).max(view.top());
        let hit = self.hit(point(position.x, y));
        if let (true, Some((_, end)), Some(at)) = (self.selecting, &mut self.selection, hit) {
            *end = at;
            cx.notify();
        }
    }

    fn drag_scroll(&self, pointer: Pixels) -> Pixels {
        if self.selecting {
            past_edge(self.list.viewport_bounds(), pointer)
        } else {
            px(0.)
        }
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        let last = self.pdf.sizes().len().saturating_sub(1);
        self.selection = Some(((0, 0), (last, usize::MAX)));
        cx.notify();
    }

    /// The selected part of a page.
    fn selected(&self, page: usize) -> Option<Range<usize>> {
        let (a, b) = self.selection?;
        let (start, end) = (a.min(b), a.max(b));
        if start == end || page < start.0 || page > end.0 {
            return None;
        }
        let from = if page == start.0 { start.1 } else { 0 };
        let to = if page == end.0 { end.1 } else { usize::MAX };
        Some(from..to)
    }

    /// Copies in the background, as the text of selected pages may not have been read yet.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let pages = 0..self.pdf.sizes().len();
        let parts: Vec<_> = pages
            .filter_map(|page| Some((page, self.selected(page)?, self.texts.get(&page).cloned())))
            .collect();
        if parts.is_empty() {
            return;
        }
        let pdf = self.pdf.clone();
        let job = cx.background_spawn(async move {
            let part = |(page, range, text): (usize, _, Option<Arc<Text>>)| match text {
                Some(text) => Ok(text.copy(&range)),
                None => Ok(pdf.text(page)?.copy(&range)),
            };
            parts
                .into_iter()
                .map(part)
                .collect::<Result<Vec<_>, PdfError>>()
        });
        cx.spawn(async move |this, cx| {
            let copied = job.await;
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                match copied {
                    Ok(parts) => {
                        this.message = None;
                        let text = parts.join("\n");
                        // Pages that are only images have no text, and the clipboard is kept.
                        if !text.trim().is_empty() {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        }
                    }
                    Err(e) => this.message = Some(format!("Not copied: {e}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn scroll(&mut self, by: Pixels, cx: &mut Context<Self>) {
        self.list.scroll_by(by);
        cx.notify();
    }

    fn page(&self, page: usize, cx: &Context<Self>) -> AnyElement {
        let size_of_page = self.page_size(page);
        let view = cx.entity();
        let drawn = view.clone();
        let sheet = canvas(
            move |bounds, window, cx| {
                // Tiles are sharp only on whole pixels of the screen.
                let scale = window.scale_factor();
                let whole = |v: Pixels| px((f32::from(v) * scale).round() / scale);
                let origin = point(whole(bounds.origin.x), whole(bounds.origin.y));
                view.update(cx, |this, _| this.on_screen.push((page, origin)));
                Bounds::new(origin, size_of_page)
            },
            move |_, bounds, window, cx| {
                window.paint_quad(fill(bounds, rgb(SURFACE)));
                let this = drawn.read(cx);
                let view = this.list.viewport_bounds();
                let rows = view.top() - bounds.top()..view.bottom() - bounds.top();
                let tiles = this.engine.images(&this.page_tiles(page, rows));
                let side = px(TILE as f32 * 96. / this.dpi);
                let mut marks = Vec::new();
                if let Some(search) = &this.search {
                    let from = search.found.partition_point(|(p, _)| *p < page);
                    let here = search.found[from..].iter().take_while(|(p, _)| *p == page);
                    for (i, (_, range)) in here.enumerate() {
                        let is_current = search.current == Some(from + i);
                        let color = if is_current { CURRENT } else { FOUND };
                        marks.extend(this.areas(page, range).into_iter().map(|a| (a, color)));
                    }
                }
                if let Some(range) = this.selected(page) {
                    let areas = this.areas(page, &range).into_iter();
                    marks.extend(areas.map(|a| (a, SELECTION)));
                }
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for (key, image) in tiles {
                        let at = point(side * key.column as f32, side * key.row as f32);
                        let area = Bounds::new(bounds.origin + at, size(side, side));
                        // Without room on the graphics card the page stays white there.
                        let _ = window.paint_image(area, area, Corners::default(), image, 0, false);
                    }
                    for (area, color) in marks {
                        window.paint_quad(fill(area + bounds.origin, rgba(color)));
                    }
                });
            },
        );
        div()
            .w_full()
            .h(size_of_page.height + GAP)
            .py(GAP / 2.)
            .flex()
            .justify_center()
            .child(
                div()
                    .flex_none()
                    .w(size_of_page.width)
                    .h(size_of_page.height)
                    .cursor_text()
                    .child(sheet.size_full()),
            )
            .into_any_element()
    }

    /// Follows the pointer while selecting. Has to come after the pages, as they tell where
    /// they are.
    fn tracker(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        canvas(
            |_, _, _| (),
            move |_, _, window, cx| {
                let this = view.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase.bubble() && event.dragging() {
                        this.update(cx, |this, cx| this.drag_to(event.position, cx));
                    }
                });
                if view.read(cx).drag_scroll(window.mouse_position().y) != px(0.) {
                    let this = view.clone();
                    window.on_next_frame(move |window, cx| {
                        let pointer = window.mouse_position();
                        this.update(cx, |this, cx| {
                            this.scroll(this.drag_scroll(pointer.y), cx);
                            this.drag_to(pointer, cx);
                        });
                    });
                }
                view.update(cx, |this, cx| {
                    this.draw_tiles(cx);
                    this.read_texts(cx);
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    fn search_bar(&self, window: &Window, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let search = self.search.as_ref()?;
        let is_reading = self.texts.len() < self.pdf.sizes().len();
        let count = match (search.found.len(), search.current) {
            _ if search.query.trim().is_empty() => String::new(),
            (0, _) if is_reading => "Searching…".into(),
            (0, _) => "No matches".into(),
            (n, Some(i)) => format!("{} of {n}", i + 1),
            (n, None) => format!("{n} matches"),
        };
        let view = cx.entity();
        let focus = self.search_focus.clone();
        let input = canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, view), cx);
            },
        );
        let is_focused = self.search_focus.is_focused(window);
        let caret = div().flex_none().w(px(1.)).h(px(16.));
        // shortcut: typing and deleting only at the end, add a caret when the app gets a shared text field
        let field = div()
            .id("find")
            .debug_selector(|| "find".into())
            .role(Role::TextInput)
            .aria_label("Find in document")
            .key_context("Find")
            .track_focus(&self.search_focus)
            .tab_index(0)
            .on_action(cx.listener(|this, _: &Backspace, _, cx| {
                let search = this.search.get_or_insert_default();
                let end = search.query.grapheme_indices(true).next_back();
                let query = search.query[..end.map_or(0, |(i, _)| i)].to_owned();
                this.set_query(query, None, cx);
            }))
            .relative()
            .w(px(220.))
            .h(px(28.))
            .px(px(8.))
            .flex()
            .items_center()
            .overflow_hidden()
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(if is_focused { ACCENT } else { LINE }))
            .child(input.absolute().top_0().left_0().size_full())
            .child(search.query.clone())
            .when(is_focused, |field| field.child(caret.bg(rgb(TEXT))));
        let bar =
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(field)
                .child(div().text_color(rgb(MUTED)).child(count))
                .when(search.found.len() > 1, |bar| {
                    bar.child(button("find-previous", "Previous", false).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.step_match(false, cx)),
                    ))
                    .child(button("find-next", "Next", false).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.step_match(true, cx)),
                    ))
                })
                .child(button("find-close", "Done", false).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.close_search(window, cx)),
                ));
        Some(bar)
    }

    /// Whether every tile on screen has been drawn.
    #[cfg(test)]
    fn is_drawn(&self) -> bool {
        let tiles = self.tiles(0.);
        !tiles.is_empty() && self.engine.missing(tiles).is_empty()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.on_screen.clear();
        self.dpi = 96. * window.scale_factor();
        let page = self.list.logical_scroll_top().item_ix + 1;
        let count = self.pdf.sizes().len();
        let status = match &self.message {
            Some(message) => message.clone(),
            None => format!("Page {} of {count}", page.min(count)).into(),
        };
        let bar = div()
            .h(px(44.))
            .flex_none()
            .px(px(16.))
            .flex()
            .items_center()
            .gap(px(8.))
            .bg(rgb(SURFACE))
            .border_b_1()
            .border_color(rgb(LINE))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(MUTED))
                    .child(status),
            )
            .children(self.search_bar(window, cx))
            .when(self.search.is_none(), |bar| {
                bar.child(button("find-open", "Find", false).on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.open_search(window, cx)),
                ))
            });
        let stop = |this: &mut Self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>| {
            this.selecting = false;
            cx.notify();
        };
        let screen = |this: &Self| this.list.viewport_bounds().size.height * 0.9;
        let pages = div()
            .id("pdf")
            .role(Role::Document)
            .key_context("Pdf")
            .track_focus(&self.focus)
            .tab_index(0)
            .relative()
            .flex_1()
            .min_h_0()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(stop))
            .on_mouse_up_out(MouseButton::Left, cx.listener(stop))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &CopyText, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &Up, _, cx| this.scroll(px(-40.), cx)))
            .on_action(cx.listener(|this, _: &Down, _, cx| this.scroll(px(40.), cx)))
            .on_action(cx.listener(move |this, _: &PageUp, _, cx| this.scroll(-screen(this), cx)))
            .on_action(cx.listener(move |this, _: &PageDown, _, cx| this.scroll(screen(this), cx)))
            .on_action(cx.listener(|this, _: &LineStart, _, cx| {
                this.list.scroll_to(ListOffset::default());
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &LineEnd, _, cx| {
                this.list.scroll_to(ListOffset {
                    item_ix: this.pdf.sizes().len(),
                    offset_in_item: px(0.),
                });
                cx.notify();
            }))
            .child(
                list(
                    self.list.clone(),
                    cx.processor(|this, i: usize, _, cx| this.page(i, cx)),
                )
                .size_full(),
            )
            .child(self.tracker(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(CANVAS))
            .text_color(rgb(TEXT))
            .text_size(px(13.))
            .on_action(cx.listener(|_, _: &FocusNext, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &FocusPrevious, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &Find, window, cx| this.open_search(window, cx)))
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.step_match(true, cx)))
            .on_action(cx.listener(|this, _: &FindPrevious, _, cx| this.step_match(false, cx)))
            .on_action(cx.listener(|this, _: &CloseFind, window, cx| this.close_search(window, cx)))
            .child(bar)
            .child(pages)
    }
}

/// Text input of the search field.
impl EntityInputHandler for PdfView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let query = &self.search.as_ref()?.query;
        let range = from_utf16(query, range.start)..from_utf16(query, range.end);
        *actual = Some(to_utf16(query, range.start)..to_utf16(query, range.end));
        query.get(range).map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let query = &self.search.as_ref()?.query;
        let end = to_utf16(query, query.len());
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let search = self.search.as_ref()?;
        let marked = search.marked.as_ref()?;
        Some(to_utf16(&search.query, marked.start)..to_utf16(&search.query, marked.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        if let Some(search) = &mut self.search {
            search.marked = None;
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_in_query(range, text, false, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_in_query(range, text, true, cx);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        field: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Input method windows open below the field.
        Some(field)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl PdfView {
    fn replace_in_query(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        mark: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(search) = &self.search else {
            return;
        };
        let mut query = search.query.clone();
        let range = match (range, &search.marked) {
            (Some(r), _) => from_utf16(&query, r.start)..from_utf16(&query, r.end),
            (None, Some(marked)) => marked.clone(),
            (None, None) => query.len()..query.len(),
        };
        let text = text.replace(char::is_control, " ");
        let marked = range.start..range.start + text.len();
        query.replace_range(range, &text);
        self.set_query(query, (mark && !text.is_empty()).then_some(marked), cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext};

    /// Letter pages with one line of text each. pdfium finds the objects without a table.
    fn pdf(lines: &[&str]) -> Pdf {
        let kids: Vec<_> = (0..lines.len())
            .map(|i| format!("{} 0 R", 4 + i * 2))
            .collect();
        let mut file = format!(
            "%PDF-1.7\n1 0 obj\n<</Type/Catalog/Pages 2 0 R>>\nendobj\n2 0 obj\n<</Type/Pages/Count {}/Kids[{}]>>\nendobj\n3 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>\nendobj\n",
            lines.len(),
            kids.join(" ")
        );
        for (i, line) in lines.iter().enumerate() {
            let (page, content) = (4 + i * 2, 5 + i * 2);
            let text = format!("BT /F 20 Tf 72 700 Td ({line}) Tj ET");
            let length = text.len();
            file += &format!(
                "{page} 0 obj\n<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Resources<</Font<</F 3 0 R>>>>/Contents {content} 0 R>>\nendobj\n{content} 0 obj\n<</Length {length}>>stream\n{text}\nendstream\nendobj\n"
            );
        }
        file += "trailer<</Root 1 0 R>>\n%%EOF";
        Pdf::open(file.into_bytes()).unwrap()
    }

    #[gpui::test]
    fn text_is_selected_copied_and_found(cx: &mut TestAppContext) {
        cx.update(crate::bind_keys);
        let pdf = pdf(&["Hello page", "nothing", "hello again", "last"]);
        let (view, cx) = cx.add_window_view(|window, cx| PdfView::new(pdf, "a.pdf", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.is_drawn());
            assert!(view.message.is_none());
        });

        let line = view.read_with(cx, |view, _| {
            view.areas(0, &(0..5))[0] + view.on_screen[0].1
        });
        let left = point(line.left() - px(5.), line.center().y);
        cx.simulate_mouse_down(left, MouseButton::Left, Modifiers::default());
        let right = point(line.right(), line.center().y);
        cx.simulate_mouse_move(right, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(right, MouseButton::Left, Modifiers::default());
        cx.simulate_keystrokes("secondary-c");
        cx.run_until_parked();
        let copied = |cx: &mut gpui::VisualTestContext| {
            cx.read_from_clipboard().and_then(|item| item.text())
        };
        assert_eq!(copied(cx).as_deref(), Some("Hello"));
        // Pages that were never on screen are copied too.
        cx.simulate_keystrokes("secondary-a secondary-c");
        cx.run_until_parked();
        let all = "Hello page\nnothing\nhello again\nlast";
        assert_eq!(copied(cx).as_deref(), Some(all));

        let state = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, _| {
                let search = view.search.as_ref().unwrap();
                let top = view.list.logical_scroll_top().item_ix;
                (
                    search.query.clone(),
                    search.found.len(),
                    search.current,
                    top,
                )
            })
        };
        cx.simulate_keystrokes("secondary-f h e l l o x backspace");
        cx.run_until_parked();
        assert_eq!(state(cx), ("hello".into(), 2, Some(0), 0));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(state(cx), ("hello".into(), 2, Some(1), 2));
        view.read_with(cx, |view, _| assert!(view.is_drawn()));
        cx.simulate_keystrokes("enter");
        assert_eq!(state(cx).2, Some(0));
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(state(cx).2, Some(1));

        // Each step of a composition replaces the one before.
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_query(String::new(), None, cx);
                for text in ["ㅎ", "하", "한"] {
                    view.replace_and_mark_text_in_range(None, text, None, window, cx);
                }
                view.replace_text_in_range(None, "한", window, cx);
                view.replace_text_in_range(None, "글", window, cx);
            });
        });
        cx.run_until_parked();
        let (query, found, current, _) = state(cx);
        assert_eq!((query.as_str(), found, current), ("한글", 0, None));
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| assert!(view.search.is_none()));
    }

    #[test]
    fn files_are_told_apart_by_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.docx");
        std::fs::write(&path, "%PDF-1.7 broken").unwrap();
        let error = crate::read_file(path).err().unwrap();
        assert!(error.contains("PDF"), "{error}");
    }
}
