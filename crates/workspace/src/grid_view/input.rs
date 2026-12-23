//! Typing into cells, pasting, clearing, undo and saving.

use std::{
    collections::BTreeSet,
    fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use calc::{Editor, Step, editable};
use codec_xlsx::Xlsx;
use engine::Journal;
use gpui::{
    Bounds, Context, EntityInputHandler, IntoElement, MouseButton, Pixels, Point, PromptLevel,
    UTF16Selection, Window, div, prelude::*, px, rgb,
};
use model::grid::{At, MAX_COLUMNS, MAX_ROWS, Place, Value};
use unicode_segmentation::UnicodeSegmentation;

use super::{Axis, COLUMN_HEADER, GridView, ROW_HEADER, bounds};
use crate::document_view::{
    ACCENT, SURFACE, TEXT,
    editing::{from_utf16, to_utf16},
    not_recorded,
};

/// Edits are calculated at once, so a larger one would hold up the window.
const MAX_EDITED: usize = 100_000;

/// A workbook that was read, with the changes that were not saved the last time.
pub struct WorkbookFile {
    file: Xlsx,
    path: PathBuf,
    editor: Editor,
    /// Or why changes are not recorded.
    journal: Result<Journal, String>,
    is_recovered: bool,
}

impl WorkbookFile {
    /// Calculates recovered changes again, so keep it off the main thread.
    pub fn read(path: PathBuf, bytes: Vec<u8>, journals: Option<&Path>) -> Result<Self, String> {
        let journal = match journals {
            Some(dir) => fs::canonicalize(&path)
                .and_then(|full| Journal::open::<Step>(dir, &full, &bytes))
                .map_err(|e| e.to_string()),
            None => Err("no user data directory".into()),
        };
        let file = Xlsx::open(bytes).map_err(|e| e.to_string())?;
        if file.book().sheets.is_empty() {
            return Err("the workbook has no sheets".into());
        }
        let book = file.book().clone();
        let replayed = journal.and_then(|(journal, steps)| {
            let mut editor = Editor::new(book.clone());
            for step in &steps {
                // Dropping the journal keeps its file, as it holds unsaved changes.
                editor.run(step).map_err(|e| e.to_string())?;
            }
            Ok((journal, editor))
        });
        let (journal, editor) = match replayed {
            Ok((journal, editor)) => (Ok(journal), editor),
            Err(e) => (Err(e), Editor::new(book.clone())),
        };
        Ok(Self {
            is_recovered: !Arc::ptr_eq(editor.book(), &book),
            file,
            path,
            editor,
            journal,
        })
    }
}

/// The file that copies are made from.
pub(super) struct Original {
    file: Arc<Mutex<Xlsx>>,
    path: PathBuf,
    /// The copy written before.
    copy: Option<PathBuf>,
    is_saving: bool,
}

/// Text that is not in its cell yet.
pub(super) struct Input {
    pub text: String,
    caret: usize,
    marked: Option<Range<usize>>,
    /// Arrow keys move the caret. Otherwise they leave the cell, as after typing over it.
    moves_caret: bool,
}

impl Input {
    fn before(&self) -> usize {
        let last = self.text[..self.caret].grapheme_indices(true).next_back();
        last.map_or(0, |(i, _)| i)
    }

    fn after(&self) -> usize {
        let next = self.text[self.caret..].graphemes(true).next();
        self.caret + next.map_or(0, str::len)
    }
}

/// A cell in quotes and what follows it, unless the quotes are part of the text.
fn quoted(text: &str) -> Option<(String, &str)> {
    let mut rest = text.strip_prefix('"')?;
    let mut cell = String::new();
    loop {
        let (inside, after) = rest.split_once('"')?;
        cell += inside;
        match after.chars().next() {
            Some('"') => {
                cell.push('"');
                rest = &after[1..];
            }
            None | Some('\t' | '\n') => return Some((cell, after)),
            _ => return None,
        }
    }
}

/// The reverse of `copied`. Also takes text of other apps.
fn pasted(text: &str) -> Vec<Vec<String>> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut rest = text.as_str();
    let mut rows = Vec::new();
    let mut row = Vec::new();
    loop {
        let (cell, after) = quoted(rest).unwrap_or_else(|| {
            let end = rest.find(['\t', '\n']).unwrap_or(rest.len());
            (rest[..end].to_owned(), &rest[end..])
        });
        row.push(cell);
        // The last line may end with a line break.
        if after.is_empty() || after == "\n" {
            rows.push(row);
            return rows;
        }
        if after.starts_with('\n') {
            rows.push(std::mem::take(&mut row));
        }
        rest = &after[1..];
    }
}

impl GridView {
    pub fn open(opened: WorkbookFile, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let WorkbookFile { file, path, .. } = opened;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut this = Self::new(file.book().clone(), &name, window, cx);
        this.editor = opened.editor;
        match opened.journal {
            Ok(journal) => this.journal = Some(journal),
            Err(e) => this.unrecorded = Some(not_recorded(e).into()),
        }
        if opened.is_recovered {
            let message = "Recovered changes that were not saved. Undo removes them one by one.";
            this.message = Some(message.into());
        }
        this.original = Some(Original {
            file: Arc::new(Mutex::new(file)),
            path,
            copy: None,
            is_saving: false,
        });
        this
    }

    fn active(&self) -> At {
        self.whole_cell(self.places[self.sheet].head).0
    }

    fn cell_place(&self, at: At) -> Place {
        let sheet = self.sheet;
        Place { sheet, at }
    }

    fn tell(&mut self, message: impl Into<gpui::SharedString>, cx: &mut Context<Self>) {
        self.message = Some(message.into());
        cx.notify();
    }

    /// Returns whether text can be typed into the active cell.
    fn begin(&mut self, moves_caret: bool, cx: &mut Context<Self>) -> bool {
        if self.input.is_some() {
            return true;
        }
        let at = self.active();
        if self.sheet().is_locked(at) {
            self.tell(calc::InputError::Locked.to_string(), cx);
            return false;
        }
        let text = if moves_caret {
            editable(self.editor.book(), self.cell_place(at))
        } else {
            String::new()
        };
        self.message = None;
        self.input = Some(Input {
            caret: text.len(),
            text,
            marked: None,
            moves_caret,
        });
        cx.notify();
        true
    }

    pub(super) fn edit_cell(&mut self, cx: &mut Context<Self>) {
        if let Some(input) = &mut self.input {
            input.moves_caret = true;
        } else {
            self.begin(true, cx);
        }
    }

    pub(super) fn cancel(&mut self, cx: &mut Context<Self>) {
        self.input = None;
        self.message = None;
        cx.notify();
    }

    /// Puts typed text into its cell. Returns false when it was refused and is still open.
    pub(crate) fn finish(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(input) = &mut self.input else {
            return true;
        };
        input.marked = None;
        let text = input.text.clone();
        let place = self.cell_place(self.active());
        let is_entered = self.enter(vec![(place, text)], cx);
        if is_entered {
            self.input = None;
        }
        is_entered
    }

    /// Like `finish`, and ends a composition of the input method too.
    pub(super) fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let is_composing = self.input.as_ref().is_some_and(|i| i.marked.is_some());
        let is_finished = self.finish(cx);
        if is_composing {
            window.notify_text_input_changed(&self.focus);
        }
        is_finished
    }

    // shortcut: calculates on the main thread, move it to the background when workbooks with very many formulas get slow to edit
    fn enter(&mut self, edits: Vec<(Place, String)>, cx: &mut Context<Self>) -> bool {
        let step = Step::Enter(edits);
        let has_changed = match self.editor.run(&step) {
            Ok(has_changed) => has_changed,
            Err(e) => {
                self.tell(e.to_string(), cx);
                return false;
            }
        };
        self.message = None;
        if has_changed {
            self.version += 1;
            self.record(&step);
        }
        cx.notify();
        true
    }

    fn record(&mut self, step: &Step) {
        if let Some(journal) = &mut self.journal {
            journal.append(Journal::line(std::slice::from_ref(step)));
        }
        self.check_journal();
    }

    fn check_journal(&mut self) {
        let error = self.journal.as_mut().and_then(Journal::take_error);
        if let Some(e) = error {
            self.unrecorded = Some(not_recorded(e).into());
        }
    }

    /// Gives up unsaved changes, so that they are not recovered later.
    pub(crate) fn discard_journal(&mut self) {
        if let Some(journal) = self.journal.take() {
            journal.discard();
        }
    }

    pub(super) fn undo(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.input.is_some() {
            return self.cancel(cx);
        }
        let before = self.editor.book().clone();
        let step = if forward { Step::Redo } else { Step::Undo };
        if self.editor.run(&step) != Ok(true) {
            return;
        }
        self.record(&step);
        self.version += 1;
        self.message = None;
        // The change may be on a sheet that is not shown.
        let after = self.editor.book();
        let is_changed = |i: &usize| {
            let changed = after.sheets[*i].changed_since(&before.sheets[*i]);
            !changed.is_empty()
        };
        if !is_changed(&self.sheet)
            && let Some(sheet) = (0..after.sheets.len()).find(is_changed)
        {
            self.sheet = sheet;
        }
        cx.notify();
    }

    /// Arrow keys.
    pub(super) fn go(&mut self, rows: i64, columns: i64, extend: bool, cx: &mut Context<Self>) {
        if let Some(input) = self.input.as_mut().filter(|i| i.moves_caret) {
            input.caret = match columns {
                0 => input.caret,
                1.. => input.after(),
                _ => input.before(),
            };
            cx.notify();
        } else if self.finish(cx) {
            self.step(rows, columns, extend, cx);
        }
    }

    /// Enter and Tab, which leave the cell in any case.
    pub(super) fn next(&mut self, rows: i64, columns: i64, cx: &mut Context<Self>) {
        if self.finish(cx) {
            self.step(rows, columns, false, cx);
        }
    }

    /// Home and End.
    pub(super) fn line_edge(&mut self, end: bool, cx: &mut Context<Self>) {
        if let Some(input) = self.input.as_mut().filter(|i| i.moves_caret) {
            input.caret = if end { input.text.len() } else { 0 };
            return cx.notify();
        }
        let last = self.sheet().size().1.saturating_sub(1);
        let column = if end { last } else { 0 };
        self.jump(|head| At { column, ..head }, cx);
    }

    pub(super) fn jump(&mut self, to: impl FnOnce(At) -> At, cx: &mut Context<Self>) {
        if self.finish(cx) {
            let head = self.places[self.sheet].head;
            self.select(to(head), false, cx);
        }
    }

    pub(super) fn delete(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(input) = &mut self.input else {
            return self.clear(cx);
        };
        let range = if forward {
            input.caret..input.after()
        } else {
            input.before()..input.caret
        };
        input.caret = range.start;
        input.text.replace_range(range, "");
        input.marked = None;
        cx.notify();
    }

    /// Empties the selected cells and keeps their formats.
    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        let (from, to) = self.selected();
        let sheet = self.sheet();
        let filled = sheet.cells(from, to);
        let filled = filled.filter(|(_, cell)| cell.value != Value::Empty);
        let is_inside = |at: &At| {
            (from.row..=to.row).contains(&at.row) && (from.column..=to.column).contains(&at.column)
        };
        let formulas = sheet.formulas.keys().copied().filter(is_inside);
        let cells: BTreeSet<At> = filled.map(|(at, _)| at).chain(formulas).collect();
        if cells.len() > MAX_EDITED {
            return self.tell("Too many cells to clear. Select fewer cells.", cx);
        }
        let edits = cells.into_iter();
        let edits: Vec<_> = edits
            .map(|at| (self.cell_place(at), String::new()))
            .collect();
        self.enter(edits, cx);
    }

    // shortcut: cells are pasted as the text they show, add a format of our own when formulas and styles are to be copied
    pub(super) fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if self.input.is_some() {
            return self.replace(None, &text, false, cx);
        }
        let rows = pasted(&text);
        if rows.iter().map(Vec::len).sum::<usize>() > MAX_EDITED {
            return self.tell("Too many cells to paste. Copy fewer cells.", cx);
        }
        let from = self.selected().0;
        let mut edits = Vec::new();
        for (row, cells) in (from.row..).zip(rows) {
            for (column, text) in (from.column..).zip(cells) {
                let at = At { row, column };
                if row >= MAX_ROWS || column >= MAX_COLUMNS {
                    return self.tell("The copied cells do not fit on the sheet here.", cx);
                }
                if self.whole_cell(at).0 == at {
                    edits.push((self.cell_place(at), text));
                } else if !text.is_empty() {
                    let message = "Merged cells are in the way. Select another place to paste.";
                    return self.tell(message, cx);
                }
            }
        }
        self.enter(edits, cx);
    }

    pub(crate) fn is_modified(&self) -> bool {
        let sheets = self.editor.book().sheets.iter().zip(&self.saved.sheets);
        let mut changed = sheets.map(|(new, old)| new.changed_since(old));
        self.input.is_some() || changed.any(|cells| !cells.is_empty())
    }

    pub(super) fn save_copy(&mut self, cx: &mut Context<Self>) {
        if !self.finish(cx) {
            return;
        }
        let book = self.editor.book().clone();
        let Some(original) = self.original.as_mut().filter(|o| !o.is_saving) else {
            return;
        };
        original.is_saving = true;
        let (file, path) = (original.file.clone(), original.path.clone());
        let copy = original.copy.clone();
        let written = book.clone();
        let job = cx.background_spawn(async move {
            // Saving only reads the original, so a panic cannot leave it half changed.
            let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
            let bytes = file.save(&written).map_err(|e| e.to_string())?;
            // Other apps refuse templates and files with macros under another extension.
            let extension = path.extension().unwrap_or_default().to_string_lossy();
            let extension = match extension.to_lowercase().as_str() {
                kept @ ("xlsm" | "xltx" | "xltm") => kept.to_owned(),
                _ => "xlsx".to_owned(),
            };
            commands::write_copy(&path, copy.as_deref(), &extension, &bytes)
                .map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                let message = match &result {
                    Ok(path) => format!("Saved as {}", path.display()),
                    Err(e) => format!("Not saved: {e}"),
                };
                if let Some(original) = &mut this.original {
                    original.is_saving = false;
                    if let Ok(path) = result {
                        original.copy = Some(path);
                        // Changes made while saving are not in the copy.
                        if Arc::ptr_eq(&book, this.editor.book())
                            && let Some(journal) = &mut this.journal
                        {
                            journal.mark_saved();
                        }
                        this.saved = book;
                        this.check_journal();
                    }
                }
                this.tell(message, cx);
            });
        })
        .detach();
    }

    pub(super) fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.finish(cx);
        if !self.is_modified() {
            self.discard_journal();
            return true;
        }
        let view = cx.weak_entity();
        let answer = window.prompt(
            PromptLevel::Warning,
            "Close without saving?",
            Some("The changes to this workbook are not saved."),
            &["Close Without Saving", "Cancel"],
            cx,
        );
        window
            .spawn(cx, async move |cx| {
                if answer.await == Ok(0) {
                    // Fails only when the window is already gone.
                    let _ = cx.update(|window, cx| {
                        let _ = view.update(cx, |this, _| this.discard_journal());
                        window.remove_window();
                    });
                }
            })
            .detach();
        false
    }

    /// The active cell, measured from the first cell on screen.
    fn active_area(&self) -> Bounds<Pixels> {
        let (first, last) = self.whole_cell(self.places[self.sheet].head);
        let (columns, rows) = self.axes();
        let span = |axis: &Axis, first: u32, last: u32| {
            let start = axis.start(first);
            let scroll = if start < axis.frozen { 0. } else { axis.scroll };
            (start - scroll, axis.start(last + 1) - start)
        };
        let (left, width) = span(&columns, first.column, last.column);
        let (top, height) = span(&rows, first.row, last.row);
        bounds(left, top, width, height)
    }

    /// The typed text over its cell.
    pub(super) fn field(&self) -> Option<impl IntoElement + use<>> {
        let input = self.input.as_ref()?;
        let area = self.active_area();
        let (before, after) = input.text.split_at(input.caret);
        // The caret is placed within a single line.
        let line = |text: &str| text.replace('\n', "↵");
        let field = div()
            .debug_selector(|| "cell-input".into())
            .absolute()
            .left(area.left())
            .top(area.top())
            .min_w(area.size.width)
            .h(area.size.height.max(px(20.)))
            .px(px(2.))
            .flex()
            .items_center()
            .whitespace_nowrap()
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(ACCENT))
            // shortcut: a click does not move the caret, add it when the app gets a shared text field
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(line(before))
            .child(div().flex_none().w(px(1.)).h(px(14.)).bg(rgb(TEXT)))
            .child(line(after));
        let cells = div()
            .absolute()
            .left(ROW_HEADER)
            .top(COLUMN_HEADER)
            .right_0()
            .bottom_0()
            .overflow_hidden();
        Some(cells.child(field))
    }

    fn replace(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        mark: bool,
        cx: &mut Context<Self>,
    ) {
        // An input method that gives up its text must not empty the cell.
        if (self.input.is_none() && text.is_empty()) || !self.begin(false, cx) {
            return;
        }
        let Some(input) = &mut self.input else {
            return;
        };
        let range = match (range, input.marked.take()) {
            (Some(r), _) => from_utf16(&input.text, r.start)..from_utf16(&input.text, r.end),
            (None, Some(marked)) => marked,
            (None, None) => input.caret..input.caret,
        };
        let text = text.replace(char::is_control, " ");
        input.caret = range.start + text.len();
        input.marked = (mark && !text.is_empty()).then_some(range.start..input.caret);
        input.text.replace_range(range, &text);
        if input.text.is_empty() && !input.moves_caret {
            self.input = None;
        }
        cx.notify();
    }
}

impl EntityInputHandler for GridView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text = &self.input.as_ref()?.text;
        let range = from_utf16(text, range.start)..from_utf16(text, range.end);
        *actual = Some(to_utf16(text, range.start)..to_utf16(text, range.end));
        text.get(range).map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let input = self.input.as_ref();
        let caret = input.map_or(0, |i| to_utf16(&i.text, i.caret));
        Some(UTF16Selection {
            range: caret..caret,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let input = self.input.as_ref()?;
        let marked = input.marked.as_ref()?;
        Some(to_utf16(&input.text, marked.start)..to_utf16(&input.text, marked.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        if let Some(input) = &mut self.input {
            input.marked = None;
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, text, false, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(range, text, true, cx);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Input method windows open below the cell.
        Some(self.active_area() + self.cells.origin)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SaveCopy, bind_keys};
    use gpui::{ClipboardItem, TestAppContext, VisualTestContext};
    use std::io::{Cursor, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn pasted_text_becomes_cells() {
        assert_eq!(
            pasted("a\t\r\n\"b\"\"\n\t\"\tc\n"),
            [["a", ""], ["b\"\n\t", "c"]]
        );
        assert_eq!(pasted("\"a\" b\n\"c"), [["\"a\" b"], ["\"c"]]);
        assert_eq!(pasted(""), [[""]]);
    }

    /// A1 is 2 and B1 twice as much.
    fn file() -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in [
            (
                "_rels/.rels",
                r#"<Relationships><Relationship Id="a" Type="x/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns:r="r"><sheets><sheet name="one" sheetId="1" r:id="a"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships><Relationship Id="a" Type="x/worksheet" Target="sheet.xml"/></Relationships>"#,
            ),
            (
                "xl/sheet.xml",
                r#"<worksheet><sheetData><row r="1"><c r="A1"><v>2</v></c><c r="B1"><f>A1*2</f><v>4</v></c></row></sheetData></worksheet>"#,
            ),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[gpui::test]
    fn cells_are_typed_undone_and_saved(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.xlsx");
        fs::write(&path, file()).unwrap();
        let opened = WorkbookFile::read(path.clone(), file(), None).unwrap();
        let (view, cx) = cx.add_window_view(|window, cx| GridView::open(opened, window, cx));
        cx.run_until_parked();
        let value = |cx: &mut VisualTestContext, row, column| {
            view.read_with(cx, |v, _| v.sheet().value(At { row, column }))
        };
        let head = |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.active());
        let text = |s: &str| Value::Text(s.into());

        cx.simulate_keystrokes("5 enter");
        assert_eq!(value(cx, 0, 0), Value::Number(5.));
        assert_eq!(value(cx, 0, 1), Value::Number(10.));
        assert_eq!(head(cx), At { row: 1, column: 0 });
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(value(cx, 0, 1), Value::Number(4.));
        view.read_with(cx, |v, _| assert!(!v.is_modified()));
        cx.simulate_keystrokes("secondary-shift-z");
        assert_eq!(value(cx, 0, 1), Value::Number(10.));

        // An open cell takes the arrow keys itself, and Escape gives up the change.
        cx.simulate_keystrokes("up f2 left 1 enter");
        assert_eq!(value(cx, 0, 0), Value::Number(15.));
        cx.simulate_keystrokes("up 9");
        cx.run_until_parked();
        assert!(cx.debug_bounds("cell-input").is_some());
        cx.simulate_keystrokes("escape");
        assert_eq!(value(cx, 0, 0), Value::Number(15.));

        // A refused formula stays open with the reason.
        cx.simulate_keystrokes("= b 1 enter");
        view.read_with(cx, |v, _| {
            assert!(v.message.is_some() && v.input.is_some());
        });
        cx.simulate_keystrokes("escape down");

        // A composition that is given up leaves the cell alone, a finished one is one step.
        let compose = |cx: &mut VisualTestContext, steps: &[&str]| {
            cx.update(|window, cx| {
                view.update(cx, |v, cx| {
                    for step in steps {
                        v.replace_and_mark_text_in_range(None, step, None, window, cx);
                    }
                });
            });
        };
        compose(cx, &["ㅎ", ""]);
        view.read_with(cx, |v, _| assert!(v.input.is_none()));
        compose(cx, &["ㅎ", "하", "한"]);
        cx.simulate_keystrokes("tab");
        assert_eq!(value(cx, 1, 0), text("한"));
        assert_eq!(head(cx), At { row: 1, column: 1 });

        cx.write_to_clipboard(ClipboardItem::new_string("1\tx\n=A1+1\t".into()));
        cx.simulate_keystrokes("secondary-v");
        assert_eq!(value(cx, 2, 1), Value::Number(16.));
        assert_eq!(value(cx, 1, 2), text("x"));
        cx.simulate_keystrokes("shift-right backspace");
        assert_eq!(value(cx, 1, 1), Value::Empty);
        assert_eq!(value(cx, 1, 2), Value::Empty);

        view.read_with(cx, |v, _| assert!(v.is_modified()));
        cx.dispatch_action(SaveCopy);
        cx.run_until_parked();
        view.read_with(cx, |v, _| assert!(!v.is_modified(), "{:?}", v.message));
        assert_eq!(fs::read(&path).unwrap(), file());
        let saved = fs::read(dir.path().join("a.edited.xlsx")).unwrap();
        let saved = Xlsx::open(saved).unwrap();
        let sheet = &saved.book().sheets[0];
        assert_eq!(sheet.value(At { row: 0, column: 1 }), Value::Number(30.));
        assert_eq!(sheet.value(At { row: 1, column: 0 }), text("한"));
        assert_eq!(sheet.formulas[&At { row: 2, column: 1 }].written(), "A1+1");
    }

    #[gpui::test]
    fn only_unsaved_changes_are_recovered(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.xlsx");
        fs::write(&path, file()).unwrap();
        let journals = dir.path().join("journals");
        let read = || WorkbookFile::read(path.clone(), file(), Some(&journals)).unwrap();
        let count = || fs::read_dir(&journals).unwrap().count();
        // A crash leaves the file of the journal as it is.
        let crash = |view: &gpui::Entity<GridView>, cx: &mut VisualTestContext| {
            view.update(cx, |v, _| drop(v.journal.take()));
        };
        let value = |view: &gpui::Entity<GridView>, cx: &mut VisualTestContext, row, column| {
            view.read_with(cx, |v, _| v.sheet().value(At { row, column }))
        };

        let opened = read();
        assert!(!opened.is_recovered);
        let (view, cx) = cx.add_window_view(|window, cx| GridView::open(opened, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("5 enter 7 enter secondary-z");
        crash(&view, cx);

        let opened = read();
        assert!(opened.is_recovered);
        let (view, cx) = cx.add_window_view(|window, cx| GridView::open(opened, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.is_modified() && v.message.is_some() && v.unrecorded.is_none());
        });
        assert_eq!(value(&view, cx, 0, 1), Value::Number(10.));
        assert_eq!(value(&view, cx, 1, 0), Value::Empty);
        cx.simulate_keystrokes("secondary-shift-z");
        assert_eq!(value(&view, cx, 1, 0), Value::Number(7.));
        cx.dispatch_action(SaveCopy);
        cx.run_until_parked();
        crash(&view, cx);
        assert_eq!(count(), 0);

        let opened = read();
        assert!(!opened.is_recovered);
        let (view, cx) = cx.add_window_view(|window, cx| GridView::open(opened, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("9 enter");
        assert_eq!(value(&view, cx, 0, 1), Value::Number(18.));
        assert!(!cx.simulate_close());
        assert_eq!(count(), 1);
        cx.simulate_prompt_answer("Close Without Saving");
        cx.run_until_parked();
        assert_eq!(count(), 0);
    }
}
