//! Window content for a workbook: the visible cells as tiles, with headers, frozen panes and
//! the selection drawn over them.

mod input;

pub use input::WorkbookFile;

use std::{collections::HashSet, sync::Arc};

use calc::Editor;
use engine::Journal;
use gpui::{
    BorderStyle, Bounds, ClickEvent, ClipboardItem, ContentMask, Context, Corners,
    ElementInputHandler, FocusHandle, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, RenderImage, Role, ScrollEvent, SharedString, TextAlign,
    TextRun, Window, canvas, div, fill, outline, point, prelude::*, px, rgb, rgba, size,
};
use model::grid::{At, MAX_COLUMNS, MAX_ROWS, Sheet, Sizes, Workbook, column_name};
use raster::{TILE, cache::TileKey};

use crate::{
    Backspace, CancelEdit, CellAbove, CellBelow, CopyText, Cut, Delete, Down, EditCell, FocusNext,
    FocusPrevious, Left, LineEnd, LineStart, NextCell, PageDown, PageUp, Paste, PreviousCell, Redo,
    Right, SaveCopy, SelectAll, SelectDown, SelectLeft, SelectRight, SelectUp, SheetBottom,
    SheetTop, Undo, Up,
    document_view::{
        ACCENT, CANVAS, LINE, MUTED, SURFACE, TEXT, button,
        editing::SELECTION,
        sheets::{Engine, MAX_TILES},
    },
    pdf_view::next_id,
};

/// Room for the numbers of the last rows.
const ROW_HEADER: Pixels = px(60.);
const COLUMN_HEADER: Pixels = px(24.);
/// Twips per window pixel.
const TWIPS: f64 = 15.;
/// Few, so that newly visible tiles do not wait long.
const BATCH: usize = 16;
/// Keeps an almost empty but very large selection from filling the memory.
const MAX_COPIED: u64 = 5_000_000;

/// Rows or columns on screen. Distances are in window pixels, as `f64` because the last rows are
/// too far down for `f32`.
struct Axis<'a> {
    sizes: &'a Sizes,
    count: u32,
    /// Size of the part that does not scroll.
    frozen: f64,
    scroll: f64,
    /// Size on screen.
    extent: f64,
}

/// Start and end on screen, and what is shown at the start as a distance in the sheet.
type Part = (f64, f64, f64);

impl Axis<'_> {
    fn start(&self, index: u32) -> f64 {
        self.sizes.start(index) as f64 / TWIPS
    }

    fn parts(&self) -> Vec<Part> {
        let frozen = self.frozen.min(self.extent);
        let parts = [
            (0., frozen, 0.),
            (frozen, self.extent, frozen + self.scroll),
        ];
        parts.into_iter().filter(|(a, b, _)| a < b).collect()
    }

    /// What is shown at a distance from the start of the view, which may be outside of it.
    fn hit(&self, at: f64) -> u32 {
        let is_frozen = self.frozen > 0. && at < self.frozen;
        let distance = if is_frozen { at } else { at + self.scroll };
        self.sizes
            .at((distance.max(0.) * TWIPS) as u64)
            .min(self.count - 1)
    }

    /// The scroll position closest to `scroll` that is within the sheet.
    fn limited(&self, scroll: f64) -> f64 {
        scroll.clamp(0., (self.start(self.count) - self.extent).max(0.))
    }

    /// The scroll position at which `index` is visible.
    fn revealing(&self, index: u32) -> f64 {
        let start = self.start(index) - self.frozen;
        if start < 0. {
            return self.scroll;
        }
        let end = self.start(index + 1) - self.extent;
        // The start wins when the cell is larger than the view.
        self.limited(self.scroll.max(end).min(start))
    }

    /// The next one that is not hidden, starting with `index` itself.
    fn shown(&self, index: i64, forward: bool) -> u32 {
        let index = index.clamp(0, i64::from(self.count) - 1) as u32;
        let distance = if forward {
            self.sizes.start(index)
        } else {
            self.sizes.start(index + 1).saturating_sub(1)
        };
        self.sizes.at(distance).min(self.count - 1)
    }

    /// Those visible in a part, with their start and size on screen.
    fn visible(&self, part: Part) -> Vec<(u32, f64, f64)> {
        let mut out = Vec::new();
        let mut distance = (part.2 * TWIPS) as u64;
        loop {
            let index = self.sizes.at(distance);
            let start = self.start(index) - part.2 + part.0;
            if index >= self.count || start >= part.1 {
                return out;
            }
            out.push((index, start, self.start(index + 1) - self.start(index)));
            // Steps over hidden ones, of which there may be a million.
            distance = self.sizes.start(index + 1);
        }
    }
}

/// Where a sheet was left.
#[derive(Clone, Copy)]
struct Place {
    scroll: (f64, f64),
    /// Where selecting began, and the cell whose content is shown.
    anchor: At,
    head: At,
}

/// What to paint, with the area each part is clipped to.
#[derive(Default)]
struct Frame {
    tiles: Vec<(Bounds<Pixels>, Bounds<Pixels>, Arc<RenderImage>)>,
    selection: Vec<(Bounds<Pixels>, Bounds<Pixels>)>,
    active: Vec<(Bounds<Pixels>, Bounds<Pixels>)>,
    /// Clip, area, text and whether it belongs to the selection.
    headers: Vec<(Bounds<Pixels>, Bounds<Pixels>, SharedString, bool)>,
    /// Edges of the frozen panes.
    edges: Vec<Bounds<Pixels>>,
}

pub struct GridView {
    editor: Editor,
    /// The state that is in a file.
    saved: Arc<Workbook>,
    original: Option<input::Original>,
    input: Option<input::Input>,
    journal: Option<Journal>,
    /// Why changes cannot be recovered after a crash. Stays in view, unlike `message`.
    unrecorded: Option<SharedString>,
    /// Counts the states of the workbook, as each has its own tiles.
    // shortcut: an edit draws all visible tiles again, give blocks their own version when that gets slow
    version: u64,
    /// The last state with all tiles on screen, shown until those of a new one are drawn.
    drawn: u64,
    id: u64,
    engine: Engine,
    sheet: usize,
    places: Vec<Place>,
    /// The part of the window that shows cells, without the headers.
    cells: Bounds<Pixels>,
    /// Screen pixels per window pixel.
    scale: f32,
    drawing: bool,
    selecting: bool,
    message: Option<SharedString>,
    focus: FocusHandle,
}

fn bounds(x: f64, y: f64, width: f64, height: f64) -> Bounds<Pixels> {
    let px = |v: f64| px(v as f32);
    Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
}

/// The text of a cell as the sheet shows it.
fn shown(book: &Workbook, sheet: &Sheet, at: At) -> String {
    sheet.cell(at).map_or(String::new(), |cell| {
        let style = book.styles.get(cell.style as usize);
        let number = style.map_or("", |s| &s.number);
        calc::show(&cell.value, number, book.from_1904)
            .text
            .to_string()
    })
}

/// Rows of cells with tabs between them, as other apps take them.
fn copied(book: &Workbook, sheet: &Sheet, from: At, to: At) -> String {
    let mut out = String::new();
    for row in from.row..=to.row {
        if row > from.row {
            out.push('\n');
        }
        for column in from.column..=to.column {
            if column > from.column {
                out.push('\t');
            }
            let text = shown(book, sheet, At { row, column });
            if text.contains(['\t', '\n', '\r', '"']) {
                out += &format!("\"{}\"", text.replace('"', "\"\""));
            } else {
                out += &text;
            }
        }
    }
    out
}

impl GridView {
    /// `book` needs at least one sheet.
    fn new(
        book: impl Into<Arc<Workbook>>,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let book = book.into();
        window.set_window_title(name);
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |this, cx| this.may_close(window, cx))
                .unwrap_or(true)
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let first = At { row: 0, column: 0 };
        let place = Place {
            scroll: (0., 0.),
            anchor: first,
            head: first,
        };
        Self {
            sheet: book.sheets.iter().position(|s| !s.is_hidden).unwrap_or(0),
            places: vec![place; book.sheets.len()],
            editor: Editor::new(book.clone()),
            saved: book,
            original: None,
            input: None,
            journal: None,
            unrecorded: None,
            version: 0,
            drawn: 0,
            id: next_id(),
            engine: cx.default_global::<Engine>().clone(),
            cells: Bounds::default(),
            scale: 1.,
            drawing: false,
            selecting: false,
            message: None,
            focus,
        }
    }

    fn sheet(&self) -> &Sheet {
        &self.editor.book().sheets[self.sheet]
    }

    fn place(&mut self) -> &mut Place {
        &mut self.places[self.sheet]
    }

    /// Columns and rows.
    fn axes(&self) -> (Axis<'_>, Axis<'_>) {
        let sheet = self.sheet();
        let axis = |sizes, count, frozen: u32, scroll, extent: Pixels| {
            let mut axis = Axis {
                sizes,
                count,
                frozen: 0.,
                scroll,
                extent: f64::from(f32::from(extent)),
            };
            axis.frozen = axis.start(frozen.min(count));
            axis
        };
        let (rows, columns) = sheet.frozen;
        let scroll = self.places[self.sheet].scroll;
        let view = self.cells.size;
        (
            axis(&sheet.columns, MAX_COLUMNS, columns, scroll.0, view.width),
            axis(&sheet.rows, MAX_ROWS, rows, scroll.1, view.height),
        )
    }

    fn scroll_to(&mut self, scroll: (f64, f64), cx: &mut Context<Self>) {
        let (columns, rows) = self.axes();
        // Tiles are sharp only on whole pixels of the screen.
        let scale = f64::from(self.scale);
        let whole = |v: f64| (v * scale).round() / scale;
        let scroll = (
            whole(columns.limited(scroll.0)),
            whole(rows.limited(scroll.1)),
        );
        self.place().scroll = scroll;
        cx.notify();
    }

    /// The cell under a point, or the closest one in that direction.
    fn hit(&self, position: Point<Pixels>) -> At {
        let from = position - self.cells.origin;
        let (columns, rows) = self.axes();
        At {
            row: rows.hit(f32::from(from.y).into()),
            column: columns.hit(f32::from(from.x).into()),
        }
    }

    /// The merged area with this cell, or the cell alone.
    fn whole_cell(&self, at: At) -> (At, At) {
        let mut merged = self.sheet().merged.iter().copied();
        let found = merged.find(|(from, to)| {
            (from.row..=to.row).contains(&at.row) && (from.column..=to.column).contains(&at.column)
        });
        found.unwrap_or((at, at))
    }

    /// The first and last selected cell, with merged areas as a whole.
    fn selected(&self) -> (At, At) {
        let Place { anchor, head, .. } = self.places[self.sheet];
        let mut from = At {
            row: anchor.row.min(head.row),
            column: anchor.column.min(head.column),
        };
        let mut to = At {
            row: anchor.row.max(head.row),
            column: anchor.column.max(head.column),
        };
        loop {
            let before = (from, to);
            for (first, last) in &self.sheet().merged {
                let touches = first.row <= to.row
                    && last.row >= from.row
                    && first.column <= to.column
                    && last.column >= from.column;
                if touches {
                    from.row = from.row.min(first.row);
                    from.column = from.column.min(first.column);
                    to.row = to.row.max(last.row);
                    to.column = to.column.max(last.column);
                }
            }
            if (from, to) == before {
                return before;
            }
        }
    }

    fn select(&mut self, head: At, extend: bool, cx: &mut Context<Self>) {
        let place = self.place();
        place.head = head;
        if !extend {
            place.anchor = head;
        }
        self.message = None;
        let (columns, rows) = self.axes();
        let scroll = (columns.revealing(head.column), rows.revealing(head.row));
        self.scroll_to(scroll, cx);
    }

    fn step(&mut self, rows: i64, columns: i64, extend: bool, cx: &mut Context<Self>) {
        let (from, to) = self.whole_cell(self.places[self.sheet].head);
        let next = |axis: &Axis, first: u32, last: u32, by: i64| match by {
            0 => first,
            1.. => axis.shown(i64::from(last) + by, true),
            _ => axis.shown(i64::from(first) + by, false),
        };
        let (across, down) = self.axes();
        let head = At {
            row: next(&down, from.row, to.row, rows),
            column: next(&across, from.column, to.column, columns),
        };
        let head = if extend {
            head
        } else {
            self.whole_cell(head).0
        };
        self.select(head, extend, cx);
    }

    fn page(&mut self, down: bool, cx: &mut Context<Self>) {
        if !self.finish(cx) {
            return;
        }
        let (_, rows) = self.axes();
        let height = (rows.extent - rows.frozen).max(0.);
        let row = self.places[self.sheet].head.row;
        let target = rows.start(row) + if down { height } else { -height };
        let target = rows.sizes.at((target.max(0.) * TWIPS) as u64);
        let by = i64::from(target) - i64::from(row);
        // Moves on even when a row is higher than the window.
        self.step(if down { by.max(1) } else { by.min(-1) }, 0, false, cx);
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if !self.leave(window, cx) {
            return;
        }
        let hit = self.hit(event.position);
        let on_columns = event.position.y < self.cells.top();
        let on_rows = event.position.x < self.cells.left();
        if on_columns || on_rows {
            let anchor = At {
                row: if on_columns { 0 } else { hit.row },
                column: if on_rows { 0 } else { hit.column },
            };
            let head = At {
                row: if on_columns { MAX_ROWS - 1 } else { hit.row },
                column: if on_rows { MAX_COLUMNS - 1 } else { hit.column },
            };
            // The far end is the head only here, so the content of the first cell is shown.
            let place = self.place();
            (place.anchor, place.head) = (head, anchor);
            cx.notify();
            return;
        }
        let extend = event.modifiers.shift;
        let hit = if extend { hit } else { self.whole_cell(hit).0 };
        self.select(hit, extend, cx);
        if event.click_count == 2 {
            self.edit_cell(cx);
        } else {
            self.selecting = true;
        }
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        if !self.finish(cx) {
            return;
        }
        let place = self.place();
        place.head = At { row: 0, column: 0 };
        place.anchor = At {
            row: MAX_ROWS - 1,
            column: MAX_COLUMNS - 1,
        };
        cx.notify();
    }

    fn copy(&mut self, cut: bool, cx: &mut Context<Self>) {
        if let Some(input) = &self.input {
            // Nothing is selected within the text, so there is nothing to cut.
            if !cut {
                cx.write_to_clipboard(ClipboardItem::new_string(input.text.clone()));
            }
            return;
        }
        let (from, to) = self.selected();
        let (rows, columns) = self.sheet().size();
        let to = At {
            row: to.row.min(rows.saturating_sub(1)).max(from.row),
            column: to.column.min(columns.saturating_sub(1)).max(from.column),
        };
        let count = u64::from(to.row - from.row + 1) * u64::from(to.column - from.column + 1);
        if count > MAX_COPIED {
            self.message = Some("Too many cells to copy. Select fewer cells.".into());
            cx.notify();
            return;
        }
        let (book, sheet) = (self.editor.book().clone(), self.sheet);
        let job = cx.background_spawn(async move { copied(&book, &book.sheets[sheet], from, to) });
        cx.spawn(async move |_, cx| {
            let text = job.await;
            cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text)));
        })
        .detach();
        if cut {
            self.clear(cx);
        }
    }

    /// The tiles of each pane with the pane and their place on screen, and up to `screens`
    /// window heights above and below.
    fn tiles(&self, screens: f64) -> Vec<(Bounds<Pixels>, Bounds<Pixels>, TileKey)> {
        let (columns, rows) = self.axes();
        let scale = f64::from(self.scale);
        let side = f64::from(TILE) / scale;
        let range = |(start, end, offset): Part, more: f64| {
            let first = ((offset - more).max(0.) / side) as u32;
            first..((offset + end - start + more) / side).ceil() as u32
        };
        let mut tiles = Vec::new();
        for y in rows.parts() {
            for x in columns.parts() {
                let pane = bounds(x.0, y.0, x.1 - x.0, y.1 - y.0) + self.cells.origin;
                for row in range(y, rows.extent * screens) {
                    for column in range(x, 0.) {
                        let left = f64::from(column) * side - x.2 + x.0;
                        let top = f64::from(row) * side - y.2 + y.0;
                        let key = TileKey {
                            document: self.id,
                            page: self.sheet,
                            content: self.version,
                            dpi: (96. * self.scale).to_bits(),
                            column,
                            row,
                        };
                        let area = bounds(left, top, side, side) + self.cells.origin;
                        tiles.push((pane, area, key));
                    }
                }
            }
        }
        tiles
    }

    /// Draws the tiles that are missing on screen, then those around it.
    fn draw_tiles(&mut self, cx: &mut Context<Self>) {
        if self.drawing {
            return;
        }
        let on_screen = self.tiles(0.).into_iter().map(|(.., key)| key).collect();
        if self.engine.missing(on_screen).is_empty() {
            self.drawn = self.version;
        }
        let mut seen = HashSet::new();
        let around = [0., 1.].into_iter().flat_map(|screens| self.tiles(screens));
        let mut keys: Vec<_> = around.map(|(_, _, key)| key).collect();
        keys.retain(|key| seen.insert(*key));
        // Asking for more than fits would drop and draw the same tiles forever.
        keys.truncate(MAX_TILES / 2);
        let mut missing = self.engine.missing(keys);
        missing.truncate(BATCH);
        if missing.is_empty() {
            return;
        }
        self.drawing = true;
        let (book, engine) = (self.editor.book().clone(), self.engine.clone());
        let job = cx.background_spawn(async move { engine.draw_cells(&book, &missing) });
        cx.spawn(async move |this, cx| {
            let drawn = job.await;
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                this.drawing = false;
                for image in this.engine.keep(drawn) {
                    cx.drop_image(image, None);
                }
                // Goes on without waiting for a frame, as windows in the background get few.
                this.draw_tiles(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn frame(&self) -> Frame {
        let mut frame = Frame::default();
        let origin = self.cells.origin;
        let tiles = self.tiles(0.);
        let before = |key: TileKey| TileKey {
            content: self.drawn,
            ..key
        };
        let keys = tiles.iter().flat_map(|(.., key)| [*key, before(*key)]);
        let images = self.engine.images(&keys.collect::<Vec<_>>());
        for (pane, area, key) in tiles {
            let image = |key| images.iter().find(|(k, _)| *k == key);
            if let Some((_, image)) = image(key).or_else(|| image(before(key))) {
                frame.tiles.push((pane, area, image.clone()));
            }
        }

        let (columns, rows) = self.axes();
        let (from, to) = self.selected();
        let head = self.whole_cell(self.places[self.sheet].head);
        // Cut a little outside of the pane, so that far edges fit in `f32` and stay invisible.
        let span = |axis: &Axis, part: Part, first: u32, last: u32| {
            let on_screen =
                |distance: f64| (distance - part.2 + part.0).clamp(part.0 - 4., part.1 + 4.);
            let start = on_screen(axis.start(first));
            (start, on_screen(axis.start(last + 1)) - start)
        };
        for y in rows.parts() {
            for x in columns.parts() {
                let pane = bounds(x.0, y.0, x.1 - x.0, y.1 - y.0) + origin;
                let area = |(first, last): (At, At)| {
                    let (left, width) = span(&columns, x, first.column, last.column);
                    let (top, height) = span(&rows, y, first.row, last.row);
                    bounds(left, top, width, height) + origin
                };
                frame.selection.push((pane, area((from, to))));
                frame.active.push((pane, area(head)));
            }
        }

        let (width, height) = (
            f64::from(f32::from(ROW_HEADER)),
            f64::from(f32::from(COLUMN_HEADER)),
        );
        for part in columns.parts() {
            let clip = bounds(part.0, -height, part.1 - part.0, height) + origin;
            for (column, start, size) in columns.visible(part) {
                let area = bounds(start, -height, size, height) + origin;
                let is_selected = (from.column..=to.column).contains(&column);
                let name = column_name(column).into();
                frame.headers.push((clip, area, name, is_selected));
            }
        }
        for part in rows.parts() {
            let clip = bounds(-width, part.0, width, part.1 - part.0) + origin;
            for (row, start, size) in rows.visible(part) {
                let area = bounds(-width, start, width, size) + origin;
                let is_selected = (from.row..=to.row).contains(&row);
                let name = (row + 1).to_string().into();
                frame.headers.push((clip, area, name, is_selected));
            }
        }
        if columns.frozen > 0. {
            let edge = bounds(columns.frozen - 1., 0., 1., rows.extent);
            frame.edges.push(edge + origin);
        }
        if rows.frozen > 0. {
            let edge = bounds(0., rows.frozen - 1., columns.extent, 1.);
            frame.edges.push(edge + origin);
        }
        frame
    }

    /// The cells, their headers and the selection.
    fn surface(&self, cx: &Context<Self>) -> impl IntoElement + Styled + use<> {
        let view = cx.entity();
        let painted = view.clone();
        canvas(
            move |bounds, window, cx| {
                view.update(cx, |this, cx| {
                    this.scale = window.scale_factor();
                    let whole = |v: Pixels| px((f32::from(v) * this.scale).round() / this.scale);
                    let origin = point(
                        whole(bounds.left() + ROW_HEADER),
                        whole(bounds.top() + COLUMN_HEADER),
                    );
                    let corner = bounds.bottom_right() - origin;
                    let cells = size(corner.x.max(px(0.)), corner.y.max(px(0.)));
                    let cells = Bounds::new(origin, cells);
                    if this.cells != cells {
                        this.cells = cells;
                        let scroll = this.places[this.sheet].scroll;
                        this.scroll_to(scroll, cx);
                    }
                    this.frame()
                })
            },
            move |bounds, frame, window, cx| {
                let cells = painted.read(cx).cells;
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    window.paint_quad(fill(bounds, rgb(CANVAS)));
                    window.paint_quad(fill(cells, rgb(SURFACE)));
                    for (clip, area, image) in frame.tiles {
                        window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                            // Without room on the graphics card the cells stay white there.
                            let _ =
                                window.paint_image(area, area, Corners::default(), image, 0, false);
                        });
                    }
                    for (clip, area) in frame.selection {
                        window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                            window.paint_quad(fill(area, rgba(SELECTION)));
                        });
                    }
                    for (clip, area) in frame.active {
                        window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                            window.paint_quad(outline(area, rgb(ACCENT), BorderStyle::Solid));
                        });
                    }
                    for edge in frame.edges {
                        window.paint_quad(fill(edge, rgb(MUTED)));
                    }
                    let font = window.text_style().font();
                    for (clip, area, text, is_selected) in frame.headers {
                        window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                            window.paint_quad(fill(area, rgb(LINE)));
                            let inside = size(area.size.width - px(1.), area.size.height - px(1.));
                            window.paint_quad(fill(Bounds::new(area.origin, inside), rgb(CANVAS)));
                            if is_selected {
                                window.paint_quad(fill(area, rgba(SELECTION)));
                            }
                            let run = TextRun {
                                len: text.len(),
                                font: font.clone(),
                                color: rgb(if is_selected { TEXT } else { MUTED }).into(),
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            };
                            let line = window.text_system().shape_line(text, px(11.), &[run], None);
                            let height = px(16.);
                            let place = point(
                                area.left() + (area.size.width - line.width()) / 2.,
                                area.top() + (area.size.height - height) / 2.,
                            );
                            // Without its glyphs the header stays empty.
                            let _ = line.paint(place, height, TextAlign::Left, None, window, cx);
                        });
                    }
                });

                let focus = painted.read(cx).focus.clone();
                let handler = ElementInputHandler::new(bounds, painted.clone());
                window.handle_input(&focus, handler, cx);
                window.on_mouse_event({
                    let view = painted.clone();
                    move |event: &MouseMoveEvent, phase, _, cx| {
                        if phase.bubble() && event.dragging() {
                            view.update(cx, |this, cx| this.drag_to(event.position, cx));
                        }
                    }
                });
                // Goes on scrolling while the pointer rests outside of the cells.
                if painted.read(cx).selecting && !cells.contains(&window.mouse_position()) {
                    let view = painted.clone();
                    window.on_next_frame(move |window, cx| {
                        let pointer = window.mouse_position();
                        view.update(cx, |this, cx| this.drag_to(pointer, cx));
                    });
                }
                painted.update(cx, |this, cx| this.draw_tiles(cx));
            },
        )
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.selecting {
            self.select(self.hit(position), true, cx);
        }
    }

    /// Name and content of the active cell.
    fn content(&self) -> String {
        let at = self.whole_cell(self.places[self.sheet].head).0;
        let sheet = self.sheet;
        let content = match &self.input {
            Some(input) => input.text.clone(),
            None => calc::editable(self.editor.book(), model::grid::Place { sheet, at }),
        };
        format!("{at}  {content}").replace(['\r', '\n'], " ")
    }
}

impl Render for GridView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content: SharedString = self.content().into();
        let outdated = self.editor.book().outdated.len();
        let bar = div()
            .h(px(44.))
            .flex_none()
            .px(px(16.))
            .flex()
            .items_center()
            .bg(rgb(SURFACE))
            .border_b_1()
            .border_color(rgb(LINE))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(self.message.clone().unwrap_or(content.clone())),
            )
            .when_some(self.unrecorded.clone(), |bar, text| {
                bar.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(rgb(MUTED))
                        .child(text),
                )
            })
            .when(outdated > 0, |bar| {
                let text = format!("Results that could not be updated: {outdated}");
                bar.child(div().flex_none().text_color(rgb(MUTED)).child(text))
            });
        let stop = |this: &mut Self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>| {
            this.selecting = false;
            cx.notify();
        };
        let cells = div()
            .id("grid")
            .role(Role::Grid)
            .aria_label(content)
            .key_context("Grid")
            .track_focus(&self.focus)
            .tab_index(0)
            .relative()
            .flex_1()
            .min_h_0()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(stop))
            .on_mouse_up_out(MouseButton::Left, cx.listener(stop))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let mut by = event.delta.pixel_delta(px(20.));
                if event.modifiers.shift && by.x == px(0.) {
                    by = point(by.y, px(0.));
                }
                let (x, y) = this.places[this.sheet].scroll;
                let by = (f64::from(f32::from(by.x)), f64::from(f32::from(by.y)));
                this.scroll_to((x - by.0, y - by.1), cx);
            }))
            .on_action(cx.listener(|this, _: &Left, _, cx| this.go(0, -1, false, cx)))
            .on_action(cx.listener(|this, _: &Right, _, cx| this.go(0, 1, false, cx)))
            .on_action(cx.listener(|this, _: &Up, _, cx| this.go(-1, 0, false, cx)))
            .on_action(cx.listener(|this, _: &Down, _, cx| this.go(1, 0, false, cx)))
            .on_action(cx.listener(|this, _: &SelectLeft, _, cx| this.go(0, -1, true, cx)))
            .on_action(cx.listener(|this, _: &SelectRight, _, cx| this.go(0, 1, true, cx)))
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.go(-1, 0, true, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.go(1, 0, true, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.page(false, cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.page(true, cx)))
            .on_action(cx.listener(|this, _: &LineStart, _, cx| this.line_edge(false, cx)))
            .on_action(cx.listener(|this, _: &LineEnd, _, cx| this.line_edge(true, cx)))
            .on_action(cx.listener(|this, _: &SheetTop, _, cx| {
                this.jump(|head| At { row: 0, ..head }, cx);
            }))
            .on_action(cx.listener(|this, _: &SheetBottom, _, cx| {
                let row = this.sheet().size().0.saturating_sub(1);
                this.jump(|head| At { row, ..head }, cx);
            }))
            .on_action(cx.listener(|this, _: &CellBelow, _, cx| this.next(1, 0, cx)))
            .on_action(cx.listener(|this, _: &CellAbove, _, cx| this.next(-1, 0, cx)))
            .on_action(cx.listener(|this, _: &NextCell, _, cx| this.next(0, 1, cx)))
            .on_action(cx.listener(|this, _: &PreviousCell, _, cx| this.next(0, -1, cx)))
            .on_action(cx.listener(|this, _: &EditCell, _, cx| this.edit_cell(cx)))
            .on_action(cx.listener(|this, _: &CancelEdit, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &Backspace, _, cx| this.delete(false, cx)))
            .on_action(cx.listener(|this, _: &Delete, _, cx| this.delete(true, cx)))
            .on_action(cx.listener(|this, _: &Cut, _, cx| this.copy(true, cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &CopyText, _, cx| this.copy(false, cx)))
            .child(self.surface(cx).size_full())
            .children(self.field());
        let sheets = self.editor.book().sheets.iter().enumerate();
        let tabs = sheets.filter(|(_, s)| !s.is_hidden).map(|(i, sheet)| {
            button(("sheet", i), sheet.name.clone(), i == self.sheet).on_click(cx.listener(
                move |this, _: &ClickEvent, window, cx| {
                    if !this.leave(window, cx) {
                        return;
                    }
                    this.sheet = i;
                    this.selecting = false;
                    this.message = None;
                    window.focus(&this.focus, cx);
                    // The window may have changed its size since the sheet was left.
                    let scroll = this.places[i].scroll;
                    this.scroll_to(scroll, cx);
                },
            ))
        });
        let tabs = div()
            .id("sheets")
            .flex_none()
            .overflow_x_scroll()
            .flex()
            .gap(px(4.))
            .px(px(16.))
            .py(px(6.))
            .bg(rgb(SURFACE))
            .border_t_1()
            .border_color(rgb(LINE))
            .children(tabs);
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(CANVAS))
            .text_color(rgb(TEXT))
            .text_size(px(13.))
            .on_action(cx.listener(|_, _: &FocusNext, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &FocusPrevious, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &Undo, _, cx| this.undo(false, cx)))
            .on_action(cx.listener(|this, _: &Redo, _, cx| this.undo(true, cx)))
            .on_action(cx.listener(|this, _: &SaveCopy, _, cx| this.save_copy(cx)))
            .child(bar)
            .child(cells)
            .child(tabs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use model::grid::{Cell, Value};

    fn at(row: u32, column: u32) -> At {
        At { row, column }
    }

    #[test]
    fn frozen_and_hidden_rows_are_found_where_they_are_shown() {
        // Rows of 20 pixels, of which the third to the last but one are hidden.
        let mut sizes = Sizes::new(300);
        sizes.push(5, MAX_ROWS - 2, 0);
        let mut axis = Axis {
            sizes: &sizes,
            count: MAX_ROWS,
            frozen: 20.,
            scroll: 40.,
            extent: 60.,
        };
        assert_eq!([10., 25., 45.].map(|p| axis.hit(p)), [0, 3, 4]);
        let rows = |axis: &Axis| -> Vec<u32> {
            let parts = axis.parts().into_iter();
            let rows = parts.flat_map(|part| axis.visible(part));
            rows.map(|(row, ..)| row).collect()
        };
        assert_eq!(rows(&axis), [0, 3, 4]);
        assert_eq!(axis.shown(5, true), MAX_ROWS - 1);
        assert_eq!(axis.shown(i64::from(MAX_ROWS) - 2, false), 4);
        assert_eq!(axis.revealing(0), 40.);
        assert_eq!(axis.revealing(1), 0.);
        assert_eq!(axis.revealing(MAX_ROWS - 1), 60.);
        axis.scroll = axis.limited(1e9);
        assert_eq!(rows(&axis), [0, 4, MAX_ROWS - 1]);
    }

    /// `cargo test --release -p workspace frames_while_scrolling -- --ignored --nocapture`
    /// In a real window with 1,000,000 cells on an Apple M4, frames took at most 2.7 ms to draw, without
    /// the graphics card, and none was late at 60 Hz.
    // shortcut: the test window neither shapes the headers nor uses the graphics card, measure a real window on a 120 Hz display for the whole frame
    #[gpui::test]
    #[ignore = "measures time"]
    fn frames_while_scrolling(cx: &mut TestAppContext) {
        let mut sheet = Sheet::new("one");
        for row in 0..100_000 {
            for column in 0..10 {
                let value = Value::Number(f64::from(row * (column + 1)));
                sheet.set(at(row, column), Cell { value, style: 0 });
            }
        }
        let book = Workbook {
            sheets: vec![sheet],
            ..Workbook::default()
        };
        let (view, cx) = cx.add_window_view(|window, cx| GridView::new(book, "a.xlsx", window, cx));
        cx.run_until_parked();
        let mut times = Vec::new();
        for i in 1..=1_000 {
            let start = std::time::Instant::now();
            view.update(cx, |view, cx| view.scroll_to((0., f64::from(i) * 100.), cx));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            times.push(start.elapsed());
            // Tiles are drawn in the background, which is not part of the frame.
            cx.run_until_parked();
        }
        times.sort();
        println!(
            "median {:?}, 99% {:?}, worst {:?}",
            times[500], times[990], times[999]
        );
    }

    #[gpui::test]
    fn cells_are_drawn_selected_and_copied(cx: &mut TestAppContext) {
        cx.update(crate::bind_keys);
        let mut first = Sheet::new("one");
        let mut set = |row, column, value| {
            let cell = Cell { value, style: 0 };
            first.set(at(row, column), cell);
        };
        set(0, 0, Value::Text("a\"b".into()));
        set(0, 1, Value::Number(1.5));
        set(1, 1, Value::Bool(true));
        set(MAX_ROWS - 1, 0, Value::Number(7.));
        first.merged.push((at(3, 0), at(4, 1)));
        first.frozen = (1, 0);
        let mut hidden = Sheet::new("hidden");
        hidden.is_hidden = true;
        let book = Workbook {
            sheets: vec![hidden, first],
            ..Workbook::default()
        };
        let (view, cx) = cx.add_window_view(|window, cx| GridView::new(book, "a.xlsx", window, cx));
        cx.run_until_parked();
        let is_drawn = |view: &GridView| {
            let keys: Vec<_> = view.tiles(0.).into_iter().map(|(.., key)| key).collect();
            !keys.is_empty() && view.engine.missing(keys).is_empty()
        };
        view.read_with(cx, |view, _| {
            assert_eq!(view.sheet, 1);
            assert!(is_drawn(view));
            let first = view.tiles(0.)[0].2;
            let images = view.engine.images(&[first]);
            let pixels = images[0].1.as_bytes(0).unwrap();
            assert!(pixels.chunks(4).any(|p| p[..3] == [0, 0, 0]), "no text");
        });
        let copy = |cx: &mut VisualTestContext| {
            cx.simulate_keystrokes("secondary-c");
            cx.run_until_parked();
            let item = cx.read_from_clipboard();
            item.and_then(|item| item.text()).unwrap_or_default()
        };

        cx.simulate_keystrokes("shift-right shift-down");
        assert_eq!(copy(cx), "\"a\"\"b\"\t1.5\n\tTRUE");
        // Two rows below the active cell is the merged area, which is stepped over as one cell.
        cx.simulate_keystrokes("home down down");
        view.read_with(cx, |view, _| {
            assert_eq!(view.selected(), (at(3, 0), at(4, 1)));
        });
        cx.simulate_keystrokes("down");
        view.read_with(cx, |view, _| assert_eq!(view.selected().0, at(5, 0)));

        cx.simulate_keystrokes("secondary-down");
        cx.run_until_parked();
        assert_eq!(copy(cx), "7");
        view.read_with(cx, |view, _| {
            assert!(is_drawn(view));
            assert!(view.content().starts_with("A1048576"));
        });
        // The first row is frozen, so it is still where it was.
        let origin = view.read_with(cx, |view, _| view.cells.origin);
        let place = origin + point(px(5.), px(5.));
        cx.simulate_click(place, Modifiers::default());
        view.read_with(cx, |view, _| assert_eq!(view.selected().0, at(0, 0)));

        // The corner between the headers selects the whole sheet.
        cx.simulate_click(origin - point(px(5.), px(5.)), Modifiers::default());
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.selected(),
                (at(0, 0), at(MAX_ROWS - 1, MAX_COLUMNS - 1))
            );
        });
    }
}
