//! Caret, selection and text input, including IME composition.
//!
//! Text being composed is only drawn; it becomes one edit when the input method commits it.

use std::{collections::HashMap, ops::Range};

use engine::{CommitError, Origin, Store, Transaction};
use gpui::{
    Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, IntoElement,
    MouseDownEvent, MouseMoveEvent, Pixels, Point, SharedString, UTF16Selection, Window, canvas,
    point, prelude::*, px,
};
use layout::names::{font_of, scripts};
use model::{
    Align, CharFormat, Document, EditError, Inline, LineSpacing, NodeId, OBJECT, Op, Paragraph,
    ParagraphFormat,
};
use unicode_segmentation::UnicodeSegmentation;

use super::{AI, DocumentView, RED};

pub(crate) const SELECTION: u32 = 0x2563eb33;

/// A selection from the anchor to the head, as byte offsets into the text of their paragraphs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Caret {
    node: NodeId,
    head: usize,
    anchor_node: NodeId,
    anchor: usize,
}

impl Caret {
    fn at(node: NodeId, head: usize) -> Self {
        Self {
            node,
            head,
            anchor_node: node,
            anchor: head,
        }
    }

    fn spans_paragraphs(&self) -> bool {
        self.anchor_node != self.node
    }

    fn is_empty(&self) -> bool {
        !self.spans_paragraphs() && self.anchor == self.head
    }

    /// The selection when it is inside one paragraph.
    fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
}

/// The selected part of a paragraph.
type Span = (NodeId, Range<usize>);

/// The selected part of every paragraph the selection touches, in reading order.
fn selected_spans(document: &Document, caret: Caret) -> Vec<Span> {
    if !caret.spans_paragraphs() {
        return vec![(caret.node, caret.range())];
    }
    let all = document.paragraphs();
    let find = |node| all.iter().position(|p| p.id == node);
    let (Some(anchor), Some(head)) = (find(caret.anchor_node), find(caret.node)) else {
        return vec![(caret.node, caret.head..caret.head)];
    };
    let (anchor, head) = ((anchor, caret.anchor), (head, caret.head));
    let (from, to) = (anchor.min(head), anchor.max(head));
    (from.0..=to.0)
        .map(|i| {
            let start = if i == from.0 { from.1 } else { 0 };
            let end = if i == to.0 { to.1 } else { all[i].text().len() };
            (all[i].id, start..end)
        })
        .collect()
}

/// Ops that delete the spans and join what is left where the document allows it, and the
/// paragraph that then holds the start of the first span. Table cells are only emptied.
// shortcut: every op searches the block list, index it when deleting thousands of paragraphs is slow
fn deletion(document: &Document, spans: &[Span]) -> Option<(Vec<Op>, NodeId)> {
    let mut left = document.clone();
    let mut ops = Vec::new();
    for (node, range) in spans.iter().filter(|(_, range)| !range.is_empty()) {
        let text = document.paragraph(*node)?.text();
        let at = count(&text[..range.start]);
        let op = Op::ReplaceText {
            node: *node,
            range: at..at + count(&text[range.clone()]),
            text: String::new(),
        };
        // An error here comes up again, and is shown, when the ops are committed.
        let _ = left.apply(op.clone());
        ops.push(op);
    }
    let mut start = spans.first()?.0;
    let mut last = start;
    for &(next, _) in &spans[1..] {
        let op = Op::MergeParagraphs { node: last, next };
        if left.apply(op.clone()).is_err() {
            last = next;
            continue;
        }
        ops.push(op);
        // An empty first paragraph gives way to the second one.
        if left.paragraph(last).is_none() {
            if start == last {
                start = next;
            }
            last = next;
        }
    }
    Some((ops, start))
}

fn count(text: &str) -> usize {
    text.graphemes(true).count()
}

/// Uncommitted input method text, shown in place of the selection.
pub(super) struct Composition {
    pub text: String,
    selected: Range<usize>,
}

/// Where the last typed edit ended, to group the next one with it.
#[derive(PartialEq)]
struct Typing {
    caret: Caret,
    version: u64,
    inserting: bool,
}

/// How offsets in the shown text differ from offsets in the paragraph text.
#[derive(Debug, Clone, Default)]
pub(super) struct Offsets {
    /// Paragraph text that is not shown.
    pub hidden: Range<usize>,
    /// Length of the text shown in its place.
    pub added: usize,
}

impl Offsets {
    pub fn shown(&self, i: usize) -> usize {
        if i <= self.hidden.start {
            i
        } else if i >= self.hidden.end {
            i - self.hidden.len() + self.added
        } else {
            self.hidden.start
        }
    }

    pub fn paragraph(&self, i: usize) -> usize {
        if i <= self.hidden.start {
            i
        } else if i < self.hidden.start + self.added {
            self.hidden.start
        } else {
            i - self.added + self.hidden.len()
        }
    }
}

#[derive(Default)]
pub(super) struct Editing {
    caret: Option<Caret>,
    /// What `caret` selects.
    selected: Vec<Span>,
    /// The mouse button went down in the document and is still held.
    pub selecting: bool,
    /// Where moving up and down started, kept across shorter lines.
    column: Option<Pixels>,
    composition: Option<Composition>,
    typing: Option<Typing>,
    /// Format chosen at the caret for the text typed next.
    next_format: Option<CharFormat>,
}

/// The document with what is only shown: text being composed and suggested changes.
pub(super) struct Shown {
    pub document: Document,
    pub offsets: HashMap<NodeId, Offsets>,
    /// Text that a suggestion adds.
    pub suggested: HashMap<NodeId, Range<usize>>,
}

/// What to draw over the text, as offsets in the shown text.
#[derive(Default)]
pub(super) struct Marks {
    pub caret: Option<(NodeId, usize)>,
    pub selected: HashMap<NodeId, Range<usize>>,
    pub is_composing: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Motion {
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineEnd,
}

/// The last whole character boundary at or before `i`.
fn snap(text: &str, i: usize) -> usize {
    text.grapheme_indices(true)
        .map(|(start, _)| start)
        .chain([text.len()])
        .take_while(|b| *b <= i)
        .last()
        .unwrap_or(0)
}

fn next_boundary(text: &str, i: usize) -> usize {
    text[i..].graphemes(true).next().map_or(i, |g| i + g.len())
}

pub(crate) fn to_utf16(text: &str, i: usize) -> usize {
    text[..i].encode_utf16().count()
}

/// How far to scroll in this frame while selecting past the top or bottom of the page.
// shortcut: faster on displays with a higher refresh rate, use the frame time when that bothers users
pub(crate) fn past_edge(page: Bounds<Pixels>, pointer: Pixels) -> Pixels {
    let past = if pointer < page.top() {
        pointer - page.top()
    } else {
        (pointer - page.bottom()).max(px(0.))
    };
    (past / 4.).max(px(-30.)).min(px(30.))
}

pub(crate) fn from_utf16(text: &str, i: usize) -> usize {
    let mut units = 0;
    text.char_indices()
        .find(|(_, c)| {
            let found = units >= i;
            units += c.len_utf16();
            found
        })
        .map_or(text.len(), |(at, _)| at)
}

/// Drops characters a document cannot store, so that saving never fails on typed or pasted text.
fn storable(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|&c| {
            matches!(c, '\n' | '\t')
                || !matches!(c, '\0'..='\u{1F}' | OBJECT | '\u{FFFE}' | '\u{FFFF}')
        })
        .collect()
}

/// The formats of the text in a byte range of the paragraph, and the part each one covers.
pub(super) fn formats_in(
    document: &Document,
    p: &Paragraph,
    range: Range<usize>,
) -> Vec<(Range<usize>, CharFormat)> {
    let mut end = 0;
    let mut formats = Vec::new();
    for inline in &p.inlines {
        let start = end;
        end += inline.len();
        let part = start.max(range.start)..end.min(range.end);
        if let Inline::Text { format, .. } = inline
            && !part.is_empty()
        {
            let format = document.styles.resolve(p.style.as_deref(), format);
            formats.push((part, format));
        }
    }
    formats
}

/// Text size in half points; 10 pt is what the format means when none is given.
pub(super) fn size_of(format: &CharFormat) -> u32 {
    format.half_points.unwrap_or(20)
}

/// The next size on offer, in half points.
fn next_size(size: u32, larger: bool) -> u32 {
    const POINTS: [u32; 16] = [8, 9, 10, 11, 12, 14, 16, 18, 20, 22, 24, 26, 28, 36, 48, 72];
    let mut steps = POINTS.iter().map(|points| points * 2);
    let next = if larger {
        steps.find(|step| *step > size)
    } else {
        steps.rfind(|step| *step < size && size <= 144)
    };
    // Outside the list: by 1 pt below it and by 10 pt above it, within what the format allows.
    next.unwrap_or(match (larger, size) {
        (true, _) => (size + 20).min(3276),
        (false, 145..) => (size - 20).max(144),
        (false, _) => size.saturating_sub(2).max(2),
    })
}

/// Whether all of the formats have a switch turned on.
pub(super) fn all_on(
    formats: &[CharFormat],
    field: fn(&mut CharFormat) -> &mut Option<bool>,
) -> bool {
    formats.iter().all(|f| *field(&mut f.clone()) == Some(true))
}

/// Where the changed text ends in `new`, or `None` when no text changed.
fn end_of_change(old: &[&Paragraph], new: &[&Paragraph]) -> Option<(NodeId, usize)> {
    let same = |(a, b): &(&&Paragraph, &&Paragraph)| {
        a.id == b.id && (a.inlines == b.inlines || a.text() == b.text())
    };
    let start = old.iter().zip(new).take_while(same).count();
    let (old, rest) = (&old[start..], &new[start..]);
    if old.is_empty() && rest.is_empty() {
        return None;
    }
    let end = old
        .iter()
        .rev()
        .zip(rest.iter().rev())
        .take_while(same)
        .count();
    let (old, changed) = (&old[..old.len() - end], &rest[..rest.len() - end]);
    if changed.is_empty() {
        // Only whole paragraphs went away.
        return match start.checked_sub(1) {
            Some(i) => Some((new[i].id, new[i].text().len())),
            None => new.first().map(|p| (p.id, 0)),
        };
    }
    let join = |all: &[&Paragraph]| all.iter().map(|p| p.text()).collect::<Vec<_>>().join("\n");
    let (old, text) = (join(old), join(changed));
    let common: usize = old
        .graphemes(true)
        .rev()
        .zip(text.graphemes(true).rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len())
        .sum();
    let mut at = text.len() - common;
    for p in changed {
        let len = p.text().len();
        if at <= len {
            return Some((p.id, at));
        }
        at -= len + 1;
    }
    None
}

impl DocumentView {
    fn paragraph_text(&self, node: NodeId) -> String {
        self.document
            .paragraph(node)
            .map(Paragraph::text)
            .unwrap_or_default()
    }

    fn set_caret(&mut self, caret: Option<Caret>) {
        self.editing.selected = caret.map_or(Vec::new(), |c| selected_spans(&self.document, c));
        self.editing.caret = caret;
        self.update_marks();
    }

    pub(super) fn shown(&self) -> Shown {
        let mut shown = Shown {
            document: (*self.document).clone(),
            offsets: HashMap::new(),
            suggested: HashMap::new(),
        };
        if let (Some(caret), Some(composition)) = (self.editing.caret, &self.editing.composition) {
            let (node, range) = (caret.node, caret.range());
            let text = self.paragraph_text(node);
            let start = &text[..range.start];
            let at = count(start);
            let replaced = Op::ReplaceText {
                node,
                range: at..at + count(&text[range.clone()]),
                text: composition.text.clone(),
            };
            if shown.document.apply(replaced).is_ok() {
                let underline = CharFormat {
                    underline: Some(true),
                    ..CharFormat::default()
                };
                let changes = self.editing.next_format.clone().unwrap_or_default();
                // Only the look depends on it.
                let _ = shown.document.apply(Op::Format {
                    node,
                    range: at..count(&[start, &composition.text].concat()),
                    changes: changes.with(underline),
                });
                let added = composition.text.len();
                let hidden = range;
                shown.offsets.insert(node, Offsets { hidden, added });
            }
        }
        let edits = self.changes.iter().filter_map(|c| c.edits.as_ref().ok());
        for (node, d) in edits.flatten() {
            let node = *node;
            // Of several suggestions for a paragraph the first one is shown.
            if shown.offsets.contains_key(&node) {
                continue;
            }
            let kept = [&*d.before, &d.removed].concat();
            let (start, at) = (count(&d.before), count(&kept));
            let end = count(&[&*kept, &d.added].concat());
            let inserted = Op::ReplaceText {
                node,
                range: at..at,
                text: d.added.clone(),
            };
            // Fails for a paragraph that the suggestion adds.
            if shown.document.apply(inserted).is_err() {
                continue;
            }
            let mut mark = |range: Range<usize>, color, is_removed| {
                let changes = CharFormat {
                    color: Some(color),
                    strike: Some(is_removed),
                    underline: Some(!is_removed),
                    ..CharFormat::default()
                };
                // Only the look depends on it.
                let _ = shown.document.apply(Op::Format {
                    node,
                    range,
                    changes,
                });
            };
            mark(start..at, RED, true);
            mark(at..end, AI, false);
            let (at, added) = (kept.len(), d.added.len());
            let hidden = at..at;
            shown.offsets.insert(node, Offsets { hidden, added });
            shown.suggested.insert(node, at..at + added);
        }
        shown
    }

    pub(super) fn marks(&self, offsets: &HashMap<NodeId, Offsets>) -> Marks {
        let shown = |node, i| offsets.get(&node).map_or(i, |o| o.shown(i));
        if let (Some(caret), Some(composition)) = (self.editing.caret, &self.editing.composition) {
            let index = caret.range().start + composition.selected.end;
            return Marks {
                caret: Some((caret.node, index)),
                is_composing: true,
                ..Marks::default()
            };
        }
        let selected = self.editing.selected.iter();
        Marks {
            caret: self.editing.caret.map(|c| (c.node, shown(c.node, c.head))),
            selected: selected
                .filter(|(_, range)| !range.is_empty())
                .map(|(node, r)| (*node, shown(*node, r.start)..shown(*node, r.end)))
                .collect(),
            is_composing: false,
        }
    }

    fn selected_in(&self, node: NodeId) -> Range<usize> {
        let found = self.editing.selected.iter().find(|(n, _)| *n == node);
        found.map_or(0..0, |(_, range)| range.clone())
    }

    fn spans_paragraphs(&self) -> bool {
        self.editing.caret.is_some_and(|c| c.spans_paragraphs())
    }

    /// Keeps the caret on an existing character after the document changed.
    pub(super) fn repair_caret(&mut self) {
        let caret = self
            .editing
            .caret
            .filter(|c| self.document.paragraph(c.node).is_some());
        let caret = match caret {
            Some(c) => {
                let head = snap(&self.paragraph_text(c.node), c.head);
                Some(match self.document.paragraph(c.anchor_node) {
                    Some(p) => Caret {
                        head,
                        anchor: snap(&p.text(), c.anchor),
                        ..c
                    },
                    None => Caret::at(c.node, head),
                })
            }
            None => {
                self.editing.composition = None;
                let first = self.document.paragraphs().first().map(|p| p.id);
                first.map(|node| Caret::at(node, 0))
            }
        };
        self.set_caret(caret);
    }

    fn place(&mut self, node: NodeId, head: usize, extend: bool, cx: &mut Context<Self>) {
        let head = snap(&self.paragraph_text(node), head);
        let caret = match self.editing.caret {
            Some(c) if extend => Caret { node, head, ..c },
            _ => Caret::at(node, head),
        };
        self.set_caret(Some(caret));
        self.editing.typing = None;
        self.editing.next_format = None;
        self.editing.column = None;
        cx.notify();
    }

    fn neighbour(&self, node: NodeId, forward: bool) -> Option<NodeId> {
        let all = self.document.paragraphs();
        let i = all.iter().position(|p| p.id == node)?;
        let i = if forward { i + 1 } else { i.checked_sub(1)? };
        all.get(i).map(|p| p.id)
    }

    pub(super) fn move_caret(&mut self, motion: Motion, extend: bool, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        let Some(caret) = self.editing.caret else {
            return;
        };
        let collapses = !extend && (caret.spans_paragraphs() || caret.anchor != caret.head);
        let selected = &self.editing.selected;
        let (node, head) = match (motion, selected.first(), selected.last()) {
            (Motion::Left, Some((node, range)), _) if collapses => (*node, range.start),
            (Motion::Right, _, Some((node, range))) if collapses => (*node, range.end),
            _ => self.destination(caret, motion),
        };
        let column = matches!(motion, Motion::Up | Motion::Down)
            .then(|| self.column(caret))
            .flatten();
        self.place(node, head, extend, cx);
        self.editing.column = column;
        self.reveal_caret();
    }

    fn column(&self, caret: Caret) -> Option<Pixels> {
        self.editing.column.or_else(|| {
            let at = self.pages.offsets(caret.node).shown(caret.head);
            Some(self.pages.all(caret.node).caret(at)?.left())
        })
    }

    fn destination(&self, caret: Caret, motion: Motion) -> (NodeId, usize) {
        let text = self.paragraph_text(caret.node);
        let forward = matches!(motion, Motion::Right | Motion::Down | Motion::LineEnd);
        match motion {
            Motion::Left if caret.head > 0 => (caret.node, snap(&text, caret.head - 1)),
            Motion::Right if caret.head < text.len() => {
                (caret.node, next_boundary(&text, caret.head))
            }
            Motion::Left | Motion::Right => self.beside(caret, forward, None),
            Motion::Up | Motion::Down => self.vertical(caret, forward),
            Motion::LineStart | Motion::LineEnd => {
                (caret.node, self.line_edge(caret, forward, &text))
            }
        }
    }

    /// The near end of the next paragraph, or the position under `x` on its nearest line.
    fn beside(&self, caret: Caret, forward: bool, x: Option<Pixels>) -> (NodeId, usize) {
        let end = |node| {
            if forward {
                self.paragraph_text(node).len()
            } else {
                0
            }
        };
        let Some(node) = self.neighbour(caret.node, forward) else {
            return (caret.node, end(caret.node));
        };
        if let Some(i) = x.and_then(|x| self.pages.all(node).edge(!forward, x)) {
            return (node, self.pages.offsets(node).paragraph(i));
        }
        let near = if forward {
            0
        } else {
            self.paragraph_text(node).len()
        };
        (node, near)
    }

    fn vertical(&self, caret: Caret, down: bool) -> (NodeId, usize) {
        let offsets = self.pages.offsets(caret.node);
        let at = offsets.shown(caret.head);
        let x = self.column(caret);
        match x.and_then(|x| self.pages.all(caret.node).beside(at, down, x)) {
            Some(i) => (caret.node, offsets.paragraph(i)),
            None => self.beside(caret, down, x),
        }
    }

    fn line_edge(&self, caret: Caret, end: bool, text: &str) -> usize {
        let lines = self.pages.all(caret.node);
        let offsets = self.pages.offsets(caret.node);
        let edge = lines.line(offsets.shown(caret.head)).map(|line| {
            let i = offsets.paragraph(if end { line.end } else { line.start });
            // The end of a wrapped line is also the start of the next one.
            let next = lines.line(line.end);
            if end && next.is_some_and(|next| next.start > line.start) {
                snap(text, i.saturating_sub(1))
            } else {
                i.min(text.len())
            }
        });
        edge.unwrap_or(if end { text.len() } else { 0 })
    }

    pub(super) fn select_all(&mut self, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        let all = self.document.paragraphs();
        if let (Some(first), Some(last)) = (all.first(), all.last()) {
            let (first, last) = (first.id, last.id);
            self.place(first, 0, false, cx);
            self.place(last, usize::MAX, true, cx);
        }
    }

    pub(super) fn mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Read the position first: committing a composition changes the text under the pointer.
        let hit = self.hit(event.position);
        window.focus(&self.focus, cx);
        if self.finish_composition(cx) {
            window.notify_text_input_changed(&self.focus);
        }
        if let Some((node, head)) = hit {
            self.editing.selecting = true;
            self.place(node, head, event.modifiers.shift, cx);
            window.notify_text_selection_changed(&self.focus);
        }
    }

    /// Extends the selection to the text on screen that is closest to the pointer.
    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if !self.editing.selecting || self.editing.composition.is_some() {
            return;
        }
        let page = self.pages.list.viewport_bounds();
        let y = position.y.min(page.bottom() - px(1.)).max(page.top());
        let position = point(position.x, y);
        if let Some((node, head)) = self.hit(position) {
            self.place(node, head, true, cx);
        }
    }

    fn drag_scroll(&self, pointer: Pixels) -> Pixels {
        if self.editing.selecting {
            past_edge(self.pages.list.viewport_bounds(), pointer)
        } else {
            px(0.)
        }
    }

    fn hit(&self, position: Point<Pixels>) -> Option<(NodeId, usize)> {
        let hit = self.pages.hit(position)?;
        // The page on screen may be older than the document.
        self.document.paragraph(hit.0).is_some().then_some(hit)
    }

    /// Commits text that is still being composed. Returns whether there was any.
    pub(crate) fn finish_composition(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(composition) = self.editing.composition.take() else {
            return false;
        };
        if let Some(caret) = self.editing.caret {
            self.replace(caret.range(), &composition.text, cx);
        }
        true
    }

    /// Replaces a byte range of the caret's paragraph and puts the caret after the new text.
    fn replace(&mut self, range: Range<usize>, new: &str, cx: &mut Context<Self>) {
        cx.notify();
        let Some(Caret { node, .. }) = self.editing.caret else {
            return;
        };
        let text = self.paragraph_text(node);
        let start = snap(&text, range.start);
        let mut end = snap(&text, range.end);
        if end < range.end {
            end = next_boundary(&text, end);
        }
        let new = storable(new);
        if start == end && new.is_empty() {
            // A composition that was given up may still be shown.
            self.lay_out(cx);
            return;
        }
        let first = count(&text[..start]);
        let mut ops = vec![Op::ReplaceText {
            node,
            range: first..first + count(&text[start..end]),
            text: new.clone(),
        }];
        if let Some(changes) = self.editing.next_format.clone().filter(|_| !new.is_empty()) {
            ops.push(Op::Format {
                node,
                range: first..count(&[&text[..start], &new].concat()),
                changes,
            });
        }
        let tx = Transaction {
            ops,
            origin: Origin::User,
            base_version: self.document.version,
        };

        let inserting = !new.is_empty();
        let new_word =
            text[..start].ends_with(char::is_whitespace) && !new.starts_with(char::is_whitespace);
        let continues = self.editing.typing.as_ref().is_some_and(|t| {
            t.version == self.document.version
                && t.inserting == inserting
                && t.caret.node == node
                && if inserting {
                    t.caret.head == start && start == end && !new_word
                } else {
                    t.caret.head == start || t.caret.head == end
                }
        });
        let saved = self.edit(cx, |store| {
            if continues {
                store.extend(tx)
            } else {
                store.commit(tx)
            }
        });
        if saved {
            self.place(node, start + new.len(), false, cx);
            self.editing.typing = self.editing.caret.map(|caret| Typing {
                caret,
                version: self.document.version,
                inserting,
            });
            self.reveal_caret();
        }
    }

    pub(super) fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        self.replace_selection(text, cx);
    }

    fn replace_selection(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.spans_paragraphs() {
            self.replace_with_lines(&[&storable(text)], cx);
        } else if let Some(caret) = self.editing.caret {
            self.replace(caret.range(), text, cx);
        }
    }

    /// Replaces the selection, starting a new paragraph between lines, as one undo step.
    fn replace_with_lines(&mut self, lines: &[&str], cx: &mut Context<Self>) -> bool {
        let selected = &self.editing.selected;
        let Some((mut ops, node)) = deletion(&self.document, selected) else {
            return false;
        };
        let (first, start) = (selected[0].0, selected[0].1.start);
        let at = count(&self.paragraph_text(first)[..start]);
        let base_version = self.document.version;
        let mut end = (node, at);
        let done = self.edit(cx, |store| {
            for (i, line) in lines.iter().enumerate() {
                let (node, at) = end;
                // Split before inserting: new text can change where characters begin.
                if i + 1 < lines.len() {
                    let new_node = store.new_id();
                    ops.push(Op::SplitParagraph { node, at, new_node });
                    end = (new_node, 0);
                }
                if !line.is_empty() {
                    ops.push(Op::ReplaceText {
                        node,
                        range: at..at,
                        text: (*line).to_owned(),
                    });
                }
            }
            store.commit(Transaction {
                ops,
                origin: Origin::User,
                base_version,
            })
        });
        if done {
            let before = if lines.len() == 1 { start } else { 0 };
            let head = before + lines.last().map_or(0, |l| l.len());
            self.place(end.0, head, false, cx);
            if lines.len() == 1 {
                // Typing goes on in the same undo step.
                self.editing.typing = self.editing.caret.map(|caret| Typing {
                    caret,
                    version: self.document.version,
                    inserting: true,
                });
            }
            self.reveal_caret();
        }
        done
    }

    pub(super) fn delete(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        let Some(caret) = self.editing.caret else {
            return;
        };
        if caret.spans_paragraphs() {
            self.replace_with_lines(&[""], cx);
            self.editing.typing = None;
            return;
        }
        let mut range = caret.range();
        if range.is_empty() {
            let text = self.paragraph_text(caret.node);
            if range.start == if forward { text.len() } else { 0 } {
                return self.merge(caret.node, forward, cx);
            }
            if forward {
                range.end = next_boundary(&text, range.end);
            } else {
                range.start = snap(&text, range.start.saturating_sub(1));
            }
        }
        self.replace(range, "", cx);
    }

    pub(super) fn new_paragraph(&mut self, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        self.replace_with_lines(&["", ""], cx);
    }

    /// Turns a format on for the selection, or off when all of it has it. Without a selection it
    /// applies to the text typed next.
    pub(super) fn toggle_format(
        &mut self,
        field: fn(&mut CharFormat) -> &mut Option<bool>,
        cx: &mut Context<Self>,
    ) {
        self.finish_composition(cx);
        let mut changes = CharFormat::default();
        *field(&mut changes) = Some(!all_on(&self.current_formats(), field));
        self.set_format(changes, cx);
    }

    /// Sets format values for the selection, or without one for the text typed next.
    pub(super) fn set_format(&mut self, changes: CharFormat, cx: &mut Context<Self>) {
        self.change_format(|_| changes.clone(), cx);
    }

    /// Makes the text one step larger or smaller. Text of several sizes keeps its differences.
    pub(super) fn step_size(&mut self, larger: bool, cx: &mut Context<Self>) {
        let step = |format: CharFormat| CharFormat {
            half_points: Some(next_size(size_of(&format), larger)),
            ..CharFormat::default()
        };
        self.change_format(step, cx);
    }

    fn change_format(
        &mut self,
        changes: impl Fn(CharFormat) -> CharFormat,
        cx: &mut Context<Self>,
    ) {
        self.finish_composition(cx);
        let Some(caret) = self.editing.caret else {
            return;
        };
        if caret.is_empty() {
            let next = self.editing.next_format.clone().unwrap_or_default();
            let changes = changes(self.format_at(caret).with(next.clone()));
            self.editing.next_format = Some(next.with(changes));
            cx.notify();
            return;
        }
        let mut edits: Vec<(NodeId, Range<usize>, CharFormat)> = Vec::new();
        for (p, selected) in self.selected_paragraphs() {
            let text = p.text();
            for (range, format) in formats_in(&self.document, p, selected) {
                let range = count(&text[..range.start])..count(&text[..range.end]);
                let changes = changes(format);
                match edits.last_mut() {
                    Some((node, last, same))
                        if *node == p.id && last.end == range.start && *same == changes =>
                    {
                        last.end = range.end;
                    }
                    _ => edits.push((p.id, range, changes)),
                }
            }
        }
        let format = |(node, range, changes)| Op::Format {
            node,
            range,
            changes,
        };
        let ops: Vec<Op> = edits
            .into_iter()
            // A run can start with an accent that belongs to the character before it.
            .filter(|(_, range, _)| !range.is_empty())
            .map(format)
            .collect();
        if ops.is_empty() {
            return;
        }
        let tx = Transaction {
            ops,
            origin: Origin::User,
            base_version: self.document.version,
        };
        self.edit(cx, |store| store.commit(tx));
    }

    /// Aligns every paragraph the selection touches, or the one with the caret.
    pub(super) fn set_align(&mut self, align: Align, cx: &mut Context<Self>) {
        let changes = |now: ParagraphFormat| ParagraphFormat {
            align: (now.align.unwrap_or_default() != align).then_some(align),
            ..ParagraphFormat::default()
        };
        self.format_paragraphs(changes, cx);
    }

    /// Moves the left edge to the next or previous half inch.
    pub(super) fn step_indent(&mut self, more: bool, cx: &mut Context<Self>) {
        const STEP: u32 = 720;
        const MAX: u32 = 31680;
        let changes = |now: ParagraphFormat| {
            let left = now.indent_left.unwrap_or(0);
            let next = match more {
                true => ((left / STEP + 1) * STEP).min(MAX),
                false => left.saturating_sub(1) / STEP * STEP,
            };
            ParagraphFormat {
                indent_left: Some(next).filter(|next| *next != left),
                ..ParagraphFormat::default()
            }
        };
        self.format_paragraphs(changes, cx);
    }

    /// Sets the line spacing, in 240ths of a single line.
    pub(super) fn set_line_spacing(&mut self, lines: u32, cx: &mut Context<Self>) {
        let new = LineSpacing::Multiple(lines);
        let changes = |now: ParagraphFormat| ParagraphFormat {
            line_spacing: (now.line_spacing.unwrap_or(LineSpacing::Multiple(240)) != new)
                .then_some(new),
            ..ParagraphFormat::default()
        };
        self.format_paragraphs(changes, cx);
    }

    /// Adds 12 points of space above or below, or removes it when every paragraph has some.
    pub(super) fn toggle_space(
        &mut self,
        field: fn(&mut ParagraphFormat) -> &mut Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let space = |mut now: ParagraphFormat| field(&mut now).unwrap_or(0);
        let layout = |(p, _): (&Paragraph, _)| self.document.styles.layout(p);
        let add = self.selected_paragraphs().any(|p| space(layout(p)) == 0);
        let changes = |now: ParagraphFormat| {
            let mut changes = ParagraphFormat::default();
            if (space(now) == 0) == add {
                *field(&mut changes) = Some(if add { 240 } else { 0 });
            }
            changes
        };
        self.format_paragraphs(changes, cx);
    }

    /// Changes every paragraph the selection touches, or the one with the caret, as one undo step.
    fn format_paragraphs(
        &mut self,
        changes: impl Fn(ParagraphFormat) -> ParagraphFormat,
        cx: &mut Context<Self>,
    ) {
        self.finish_composition(cx);
        let ops: Vec<Op> = self
            .selected_paragraphs()
            .map(|(p, _)| (p, changes(self.document.styles.layout(p))))
            .filter(|(_, changes)| *changes != ParagraphFormat::default())
            .map(|(p, changes)| Op::FormatParagraph {
                node: p.id,
                format: p.format.with(changes),
            })
            .collect();
        if ops.is_empty() {
            return;
        }
        let tx = Transaction {
            ops,
            origin: Origin::User,
            base_version: self.document.version,
        };
        self.edit(cx, |store| store.commit(tx));
        self.editing.typing = None;
    }

    fn align_of(&self, p: &Paragraph) -> Align {
        self.document.styles.layout(p).align.unwrap_or_default()
    }

    /// Whether every paragraph the selection touches is aligned this way.
    pub(super) fn is_aligned(&self, align: Align) -> bool {
        self.selected_paragraphs()
            .all(|(p, _)| self.align_of(p) == align)
    }

    fn selected_paragraphs(&self) -> impl Iterator<Item = (&Paragraph, Range<usize>)> {
        let selected = &self.editing.selected;
        let first = selected.first().map(|(node, _)| *node);
        let all = self.document.paragraphs().into_iter();
        all.skip_while(move |p| Some(p.id) != first)
            .zip(selected)
            .map(|(p, (_, range))| (p, range.clone()))
    }

    /// The formats of the selected text, or of the text typed next.
    fn current_formats(&self) -> Vec<CharFormat> {
        match self.editing.caret {
            Some(caret) if caret.is_empty() => {
                let next = self.editing.next_format.clone().unwrap_or_default();
                vec![self.format_at(caret).with(next)]
            }
            _ => self
                .selected_paragraphs()
                .flat_map(|(p, range)| formats_in(&self.document, p, range))
                .map(|(_, format)| format)
                .collect(),
        }
    }

    /// The font of the selected letters, or of the text typed next.
    pub(super) fn font_label(&self) -> SharedString {
        let mut names: Vec<Option<String>> = Vec::new();
        let mut add = |format: &CharFormat, east_asian| {
            let name = font_of(format, east_asian).map(String::from);
            if !names.contains(&name) {
                names.push(name);
            }
        };
        if self.editing.caret.is_some_and(|c| c.is_empty()) {
            for format in self.current_formats() {
                add(&format, false);
            }
        } else {
            for (p, selected) in self.selected_paragraphs() {
                let text = p.text();
                for (range, format) in formats_in(&self.document, p, selected) {
                    let text = &text[range];
                    for (part, east_asian) in scripts(text) {
                        // Spaces between Korean words would count as Latin text.
                        if text[part].contains(char::is_alphanumeric) {
                            add(&format, east_asian);
                        }
                    }
                }
            }
        }
        match names.as_slice() {
            [Some(name)] => name.clone().into(),
            [] | [None] => "Font".into(),
            _ => "–".into(),
        }
    }

    /// What the format bar shows. It is there for selected text and for a format chosen at the
    /// caret, and stays out of the way while the mouse is selecting.
    pub(super) fn bar_formats(&self) -> Option<Vec<CharFormat>> {
        let is_empty = self.editing.caret?.is_empty();
        if self.editing.selecting || is_empty && self.editing.next_format.is_none() {
            return None;
        }
        Some(self.current_formats()).filter(|f| !f.is_empty())
    }

    /// The lines of the selection that are drawn in this frame, or the caret without one.
    pub(super) fn selection_on_screen(&self) -> Vec<Bounds<Pixels>> {
        match self.editing.caret {
            Some(caret) if caret.is_empty() => self.pages.caret().into_iter().collect(),
            _ => self.pages.selection(),
        }
    }

    /// The format that text typed at the caret takes over.
    fn format_at(&self, caret: Caret) -> CharFormat {
        let typed = self.document.paragraph(caret.node).and_then(|p| {
            let at = count(&p.text()[..caret.head]);
            let mut typed = p.clone();
            typed.inlines = p.replaced(at..at, "x").ok()?;
            let formats = formats_in(&self.document, &typed, caret.head..caret.head + 1);
            formats.first().map(|(_, format)| format.clone())
        });
        typed.unwrap_or_default()
    }

    /// Joins the paragraph with the next or previous one. Does nothing next to a table or cell edge.
    fn merge(&mut self, node: NodeId, forward: bool, cx: &mut Context<Self>) {
        let Some(other) = self.neighbour(node, forward) else {
            return;
        };
        let (node, next) = if forward {
            (node, other)
        } else {
            (other, node)
        };
        let op = Op::MergeParagraphs { node, next };
        if let Err(EditError::NotAdjacent(_)) = (*self.document).clone().apply(op.clone()) {
            return;
        }
        let head = self.paragraph_text(node).len();
        let tx = Transaction {
            ops: vec![op],
            origin: Origin::User,
            base_version: self.document.version,
        };
        if self.edit(cx, |store| store.commit(tx)) {
            // An empty first paragraph gives way to the second one.
            let left = self.document.paragraph(node).map_or(next, |p| p.id);
            self.place(left, head, false, cx);
            self.reveal_caret();
        }
    }

    pub(super) fn copy(&mut self, cut: bool, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        let selected = &self.editing.selected;
        if selected.iter().all(|(_, r)| r.is_empty()) && !self.spans_paragraphs() {
            return;
        }
        let objects =
            |(node, range): &Span| self.paragraph_text(*node)[range.clone()].contains(OBJECT);
        // shortcut: the clipboard holds only text, allow this when it can hold objects
        if cut && selected.iter().any(objects) {
            self.message =
                Some("Images and other objects cannot be cut. Press Delete to remove them.".into());
            return cx.notify();
        }
        let lines: Vec<String> = selected
            .iter()
            .map(|(node, range)| self.paragraph_text(*node)[range.clone()].replace(OBJECT, ""))
            .collect();
        cx.write_to_clipboard(ClipboardItem::new_string(lines.join("\n")));
        if cut {
            self.replace_selection("", cx);
            self.editing.typing = None;
        }
    }

    pub(super) fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = storable(&text);
            self.finish_composition(cx);
            self.editing.typing = None;
            if text.contains('\n') {
                self.replace_with_lines(&text.split('\n').collect::<Vec<_>>(), cx);
            } else {
                self.replace_selection(&text, cx);
            }
            self.editing.typing = None;
        }
    }

    /// Runs undo or redo and moves the caret to what changed.
    pub(super) fn step(
        &mut self,
        run: fn(&mut Store) -> Result<Option<Origin>, CommitError>,
        cx: &mut Context<Self>,
    ) {
        self.finish_composition(cx);
        let before = self.document.clone();
        self.edit(cx, run);
        let after = self.document.clone();
        if let Some((node, head)) = end_of_change(&before.paragraphs(), &after.paragraphs()) {
            self.place(node, head, false, cx);
            self.reveal_caret();
        }
    }

    /// Connects the platform's text input to this view while the document has focus.
    pub(super) fn input_layer(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        let focus = self.focus.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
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
                            this.pages.list.scroll_by(this.drag_scroll(pointer.y));
                            this.drag_to(pointer, cx);
                        });
                    });
                }
                window.handle_input(&focus, ElementInputHandler::new(bounds, view), cx);
            },
        )
        .absolute()
        .size_full()
    }

    /// The caret's paragraph as the input method sees it, and where the composition is in it.
    fn input_text(&self) -> Option<(String, Option<Range<usize>>)> {
        let caret = self.editing.caret?;
        let mut text = self.paragraph_text(caret.node);
        let marked = self.editing.composition.as_ref().map(|c| {
            let range = caret.range();
            text.replace_range(range.clone(), &c.text);
            range.start..range.start + c.text.len()
        });
        Some((text, marked))
    }

    /// The paragraph range that input for `range` replaces.
    fn input_target(&self, range: Option<Range<usize>>) -> Option<Range<usize>> {
        let selected = self.editing.caret?.range();
        let Some(range) = range else {
            return Some(selected);
        };
        let (text, marked) = self.input_text()?;
        let range = from_utf16(&text, range.start)..from_utf16(&text, range.end);
        Some(match marked {
            // The composition is always replaced as a whole.
            Some(m) => {
                range.start.min(selected.start)..selected.end + range.end.saturating_sub(m.end)
            }
            None => range,
        })
    }

    fn input_position(&self, i: usize) -> Option<Bounds<Pixels>> {
        let node = self.editing.caret?.node;
        let i = match self.editing.composition {
            Some(_) => i,
            None => self.pages.offsets(node).shown(i),
        };
        self.pages.visible(node).caret(i)
    }
}

impl EntityInputHandler for DocumentView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let (text, _) = self.input_text()?;
        let range = from_utf16(&text, range.start)..from_utf16(&text, range.end);
        *adjusted = Some(to_utf16(&text, range.start)..to_utf16(&text, range.end));
        text.get(range).map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let caret = self.editing.caret?;
        let (text, marked) = self.input_text()?;
        let range = match (&self.editing.composition, marked) {
            (Some(c), Some(m)) => m.start + c.selected.start..m.start + c.selected.end,
            _ => self.selected_in(caret.node),
        };
        Some(UTF16Selection {
            range: to_utf16(&text, range.start)..to_utf16(&text, range.end),
            reversed: self.editing.composition.is_none()
                && !range.is_empty()
                && caret.head == range.start,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let (text, marked) = self.input_text()?;
        marked.map(|m| to_utf16(&text, m.start)..to_utf16(&text, m.end))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.finish_composition(cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The input method knows only the caret's paragraph, so its range cannot cover this.
        if self.spans_paragraphs() {
            self.replace_selection(text, cx);
        } else if let Some(target) = self.input_target(range) {
            self.editing.composition = None;
            self.replace(target, text, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = if self.spans_paragraphs() {
            if !self.replace_with_lines(&[""], cx) {
                return;
            }
            None
        } else {
            range
        };
        let Some(target) = self.input_target(range) else {
            return;
        };
        self.editing.composition = None;
        let text = storable(new_text);
        if text.is_empty() {
            return self.replace(target, "", cx);
        }
        // The composed text is not laid out yet.
        self.pages.outdated = true;
        if let Some(mut caret) = self.editing.caret {
            (caret.anchor, caret.head) = (target.start, target.end);
            self.set_caret(Some(caret));
        }
        let selected = match selected {
            Some(s) => from_utf16(&text, s.start)..from_utf16(&text, s.end),
            None => text.len()..text.len(),
        };
        self.editing.composition = Some(Composition { text, selected });
        self.lay_out(cx);
        self.reveal_caret();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (text, _) = self.input_text()?;
        self.input_position(from_utf16(&text, range.start))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let (text, marked) = self.input_text()?;
        let node = self.editing.caret?.node;
        let i = self.pages.visible(node).index_at(position);
        let i = if marked.is_some() {
            i
        } else {
            self.pages.offsets(node).paragraph(i)
        };
        Some(to_utf16(&text, snap(&text, i)))
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        self.editing.caret.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{Block, Table};
    use std::sync::Arc;

    #[test]
    fn offsets_skip_text_that_is_only_shown() {
        // "ab[cd]ef" with "XYZ" shown after the removed text, as in a suggestion.
        let diff = Offsets {
            hidden: 4..4,
            added: 3,
        };
        assert_eq!([0, 4, 5].map(|i| diff.shown(i)), [0, 4, 8]);
        assert_eq!([4, 5, 7, 8].map(|i| diff.paragraph(i)), [4, 4, 4, 5]);
        // "cd" replaced by a composition.
        let composing = Offsets {
            hidden: 2..4,
            added: 3,
        };
        assert_eq!([2, 3, 4, 5].map(|i| composing.shown(i)), [2, 2, 5, 6]);
        assert_eq!([2, 4, 5, 6].map(|i| composing.paragraph(i)), [2, 2, 4, 5]);
    }

    #[test]
    fn deleting_across_a_table_empties_cells_and_joins_the_rest() {
        let paragraph = |id, text: &str, parent| {
            Arc::new(Block::Paragraph(Paragraph {
                id: NodeId(id),
                style: None,
                inlines: vec![Inline::Text {
                    text: text.into(),
                    format: Default::default(),
                }],
                source: 0..0,
                parent,
                ends_section: false,
                format: ParagraphFormat::default(),
            }))
        };
        let cell = |block| model::Cell {
            blocks: vec![block],
            span: 1,
            continues: false,
            align: Default::default(),
            margins: Default::default(),
            borders: Default::default(),
            fill: None,
        };
        let table = Arc::new(Block::Table(Table {
            id: NodeId(2),
            columns: Vec::new(),
            rows: vec![model::Row {
                cells: vec![cell(paragraph(3, "cd", 1)), cell(paragraph(4, "ef", 2))],
                ..Default::default()
            }],
        }));
        let mut document = Document {
            version: 0,
            blocks: vec![
                paragraph(1, "ab", 0),
                table,
                paragraph(5, "gh", 0),
                paragraph(6, "ij", 0),
            ],
            styles: Arc::default(),
        };
        // Selected backwards.
        let caret = Caret {
            node: NodeId(1),
            head: 1,
            anchor_node: NodeId(6),
            anchor: 1,
        };
        let spans = selected_spans(&document, caret);
        let (ops, start) = deletion(&document, &spans).unwrap();
        for op in ops {
            document.apply(op).unwrap();
        }
        assert_eq!(start, NodeId(1));
        let texts: Vec<_> = document.paragraphs().iter().map(|p| p.text()).collect();
        assert_eq!(texts, ["a", "", "", "j"]);
    }

    #[test]
    fn sizes_step_through_the_list_and_past_its_ends() {
        let steps = |larger, sizes: &[u32]| -> Vec<u32> {
            sizes.iter().map(|s| next_size(*s, larger)).collect()
        };
        assert_eq!(
            steps(true, &[2, 20, 23, 144, 3270]),
            [16, 22, 24, 164, 3276]
        );
        assert_eq!(
            steps(false, &[2, 16, 22, 23, 144, 150, 164]),
            [2, 14, 20, 22, 96, 144, 144]
        );
    }

    #[test]
    fn utf16_offsets_round_trip() {
        let text = "a한😀b";
        for (i, _) in text.char_indices().chain([(text.len(), ' ')]) {
            assert_eq!(from_utf16(text, to_utf16(text, i)), i);
        }
        assert_eq!(from_utf16(text, 99), text.len());
    }

    #[test]
    fn unstorable_characters_are_dropped() {
        assert_eq!(storable("a\r\nb\rc\u{7}\t\u{FFFC}\u{FFFF}"), "a\nb\nc\t");
    }
}
