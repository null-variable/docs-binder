//! Caret, selection and text input, including IME composition.
//!
//! Text being composed is only drawn; it becomes one edit when the input method commits it.

use std::{collections::HashMap, ops::Range};

use engine::{CommitError, Origin, Store, Transaction};
use gpui::{
    Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, IntoElement,
    MouseDownEvent, MouseMoveEvent, Pixels, Point, TextLayout, UTF16Selection, Window, canvas,
    fill, point, prelude::*, px, rgb, rgba, size,
};
use model::{EditError, NodeId, OBJECT, Op, Paragraph};
use unicode_segmentation::UnicodeSegmentation;

use super::{ACCENT, DocumentView, TEXT};

const SELECTION: u32 = 0x2563eb33;

/// Byte offsets into the text of one paragraph.
// shortcut: a selection stays inside one paragraph, extend it when users need to edit several at once
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Caret {
    node: NodeId,
    anchor: usize,
    head: usize,
}

impl Caret {
    fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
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
    fn shown(&self, i: usize) -> usize {
        if i <= self.hidden.start {
            i
        } else if i >= self.hidden.end {
            i - self.hidden.len() + self.added
        } else {
            self.hidden.start
        }
    }

    fn paragraph(&self, i: usize) -> usize {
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
    composition: Option<Composition>,
    typing: Option<Typing>,
    /// Paragraphs on screen in the last frame.
    pub painted: HashMap<NodeId, (TextLayout, Offsets)>,
}

impl Editing {
    pub fn composition_in(&self, node: NodeId) -> Option<(Range<usize>, &Composition)> {
        let caret = self.caret.filter(|c| c.node == node)?;
        Some((caret.range(), self.composition.as_ref()?))
    }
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

fn to_utf16(text: &str, i: usize) -> usize {
    text[..i].encode_utf16().count()
}

fn from_utf16(text: &str, i: usize) -> usize {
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

/// Where the changed text ends in `new`, or `None` when nothing changed.
fn end_of_change(old: &[&Paragraph], new: &[&Paragraph]) -> Option<(NodeId, usize)> {
    let same = |(a, b): &(&&Paragraph, &&Paragraph)| a.id == b.id && a.inlines == b.inlines;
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

fn index_at(layout: &TextLayout, position: Point<Pixels>) -> usize {
    layout
        .index_for_position(position)
        .unwrap_or_else(|nearest| nearest)
}

impl DocumentView {
    fn paragraph_text(&self, node: NodeId) -> String {
        self.document
            .paragraph(node)
            .map(Paragraph::text)
            .unwrap_or_default()
    }

    /// Keeps the caret on an existing character after the document changed.
    pub(super) fn repair_caret(&mut self) {
        let caret = self
            .editing
            .caret
            .filter(|c| self.document.paragraph(c.node).is_some());
        self.editing.caret = match caret {
            Some(c) => {
                let text = self.paragraph_text(c.node);
                Some(Caret {
                    anchor: snap(&text, c.anchor),
                    head: snap(&text, c.head),
                    ..c
                })
            }
            None => {
                self.editing.composition = None;
                self.document.paragraphs().first().map(|p| Caret {
                    node: p.id,
                    anchor: 0,
                    head: 0,
                })
            }
        };
    }

    fn place(&mut self, node: NodeId, head: usize, extend: bool, cx: &mut Context<Self>) {
        let head = snap(&self.paragraph_text(node), head);
        let anchor = match self.editing.caret {
            Some(c) if extend && c.node == node => c.anchor,
            _ => head,
        };
        self.editing.caret = Some(Caret { node, anchor, head });
        self.editing.typing = None;
        cx.notify();
    }

    fn reveal_caret(&self) {
        let Some(caret) = self.editing.caret else {
            return;
        };
        let view = self.blocks.viewport_bounds();
        let visible = self
            .editing
            .painted
            .get(&caret.node)
            .and_then(|(layout, offsets)| {
                let top = layout.position_for_index(offsets.shown(caret.head))?.y;
                Some(top >= view.top() && top + layout.line_height() <= view.bottom())
            });
        if visible != Some(true)
            && let Some(i) = self
                .document
                .blocks
                .iter()
                .position(|b| b.paragraph(caret.node).is_some())
        {
            self.blocks.scroll_to_reveal_item(i);
        }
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
        let text = self.paragraph_text(caret.node);
        let forward = matches!(motion, Motion::Right | Motion::Down | Motion::LineEnd);
        let selected = caret.range();
        let (node, head) = match motion {
            Motion::Left if !extend && !selected.is_empty() => (caret.node, selected.start),
            Motion::Right if !extend && !selected.is_empty() => (caret.node, selected.end),
            Motion::Left if caret.head > 0 => (caret.node, snap(&text, caret.head - 1)),
            Motion::Right if caret.head < text.len() => {
                (caret.node, next_boundary(&text, caret.head))
            }
            Motion::Left | Motion::Right => self.beside(caret, forward, extend, None),
            Motion::Up | Motion::Down => self.vertical(caret, forward, extend),
            Motion::LineStart | Motion::LineEnd => {
                (caret.node, self.line_edge(caret, forward, &text))
            }
        };
        self.place(node, head, extend, cx);
        self.reveal_caret();
    }

    /// The near end of the next paragraph, or the position under `x` on its nearest line.
    fn beside(
        &self,
        caret: Caret,
        forward: bool,
        extend: bool,
        x: Option<Pixels>,
    ) -> (NodeId, usize) {
        let end = |node| {
            if forward {
                self.paragraph_text(node).len()
            } else {
                0
            }
        };
        let Some(node) = self.neighbour(caret.node, forward).filter(|_| !extend) else {
            return (caret.node, end(caret.node));
        };
        if let (Some(x), Some((layout, offsets))) = (x, self.editing.painted.get(&node)) {
            let half = layout.line_height() * 0.5;
            let bounds = layout.bounds();
            let y = if forward {
                bounds.top() + half
            } else {
                bounds.bottom() - half
            };
            return (node, offsets.paragraph(index_at(layout, point(x, y))));
        }
        let near = if forward {
            0
        } else {
            self.paragraph_text(node).len()
        };
        (node, near)
    }

    // shortcut: the column is not remembered across short lines, store it when users miss it
    fn vertical(&self, caret: Caret, down: bool, extend: bool) -> (NodeId, usize) {
        let Some((layout, offsets)) = self.editing.painted.get(&caret.node) else {
            return self.beside(caret, down, extend, None);
        };
        let Some(at) = layout.position_for_index(offsets.shown(caret.head)) else {
            return self.beside(caret, down, extend, None);
        };
        let y = at.y + layout.line_height() * if down { 1.5 } else { -0.5 };
        if y > layout.bounds().top() && y < layout.bounds().bottom() {
            let i = index_at(layout, point(at.x, y));
            (caret.node, offsets.paragraph(i))
        } else {
            self.beside(caret, down, extend, Some(at.x))
        }
    }

    fn line_edge(&self, caret: Caret, end: bool, text: &str) -> usize {
        let edge = self
            .editing
            .painted
            .get(&caret.node)
            .and_then(|(layout, offsets)| {
                let at = layout.position_for_index(offsets.shown(caret.head))?;
                let bounds = layout.bounds();
                let x = if end {
                    bounds.right() + px(1.)
                } else {
                    bounds.left()
                };
                let i = index_at(layout, point(x, at.y + layout.line_height() * 0.5));
                // The end of a wrapped line is also the start of the next one.
                let wrapped = end && layout.position_for_index(i).is_some_and(|p| p.y > at.y);
                let i = offsets.paragraph(i).min(text.len());
                Some(if wrapped {
                    snap(text, i.saturating_sub(1))
                } else {
                    i
                })
            });
        edge.unwrap_or(if end { text.len() } else { 0 })
    }

    pub(super) fn select_paragraph(&mut self, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        if let Some(caret) = self.editing.caret {
            self.place(caret.node, 0, false, cx);
            self.place(caret.node, usize::MAX, true, cx);
        }
    }

    pub(super) fn mouse_down(
        &mut self,
        node: NodeId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Read the position first: committing a composition changes the text under the pointer.
        let head = self.hit(node, event.position);
        window.focus(&self.focus, cx);
        if self.finish_composition(cx) {
            window.notify_text_input_changed(&self.focus);
        }
        if let Some(head) = head {
            self.place(node, head, event.modifiers.shift, cx);
            window.notify_text_selection_changed(&self.focus);
        }
    }

    pub(super) fn mouse_drag(
        &mut self,
        node: NodeId,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        if event.dragging()
            && self.editing.composition.is_none()
            && self.editing.caret.is_some_and(|c| c.node == node)
            && let Some(head) = self.hit(node, event.position)
        {
            self.place(node, head, true, cx);
        }
    }

    fn hit(&self, node: NodeId, position: Point<Pixels>) -> Option<usize> {
        let (layout, offsets) = self.editing.painted.get(&node)?;
        Some(offsets.paragraph(index_at(layout, position)))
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
            return;
        }
        let count = |s: &str| s.graphemes(true).count();
        let first = count(&text[..start]);
        let tx = Transaction {
            ops: vec![Op::ReplaceText {
                node,
                range: first..first + count(&text[start..end]),
                text: new.clone(),
            }],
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
        if let Some(caret) = self.editing.caret {
            self.replace(caret.range(), text, cx);
        }
    }

    pub(super) fn delete(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        let Some(caret) = self.editing.caret else {
            return;
        };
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
        let Some(caret) = self.editing.caret else {
            return;
        };
        let (node, range) = (caret.node, caret.range());
        let text = self.paragraph_text(node);
        let count = |s: &str| s.graphemes(true).count();
        let at = count(&text[..range.start]);
        let mut ops = Vec::new();
        if !range.is_empty() {
            ops.push(Op::ReplaceText {
                node,
                range: at..at + count(&text[range]),
                text: String::new(),
            });
        }
        let base_version = self.document.version;
        let mut created = node;
        let done = self.edit(cx, |store| {
            created = store.new_id();
            ops.push(Op::SplitParagraph {
                node,
                at,
                new_node: created,
            });
            store.commit(Transaction {
                ops,
                origin: Origin::User,
                base_version,
            })
        });
        if done {
            self.place(created, 0, false, cx);
            self.reveal_caret();
        }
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
        let Some(caret) = self.editing.caret else {
            return;
        };
        let range = caret.range();
        if range.is_empty() {
            return;
        }
        let text = self.paragraph_text(caret.node)[range.clone()].replace(OBJECT, "");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        if cut {
            self.replace(range, "", cx);
        }
    }

    pub(super) fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.editing.typing = None;
            self.insert(&text, cx);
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

    /// Draws the selection and caret of a paragraph and records its layout for hit testing.
    pub(super) fn caret_layer(
        &self,
        node: NodeId,
        layout: TextLayout,
        offsets: Offsets,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let view = cx.entity();
        let focus = self.focus.clone();
        let caret = self.editing.caret.filter(|c| c.node == node);
        let composed = self.editing.composition.as_ref().map(|c| c.selected.end);
        canvas(
            |_, _, _| (),
            move |_, _, window, cx| {
                if let Some(caret) = caret
                    && focus.is_focused(window)
                {
                    let selected = caret.range();
                    if composed.is_none() && !selected.is_empty() {
                        let range = offsets.shown(selected.start)..offsets.shown(selected.end);
                        for bounds in selection_bounds(&layout, range) {
                            window.paint_quad(fill(bounds, rgba(SELECTION)));
                        }
                    }
                    let head = match composed {
                        Some(end) => selected.start + end,
                        None => offsets.shown(caret.head),
                    };
                    if let Some(at) = layout.position_for_index(head) {
                        let bounds = Bounds::new(at, size(px(1.5), layout.line_height()));
                        let color = if composed.is_some() { ACCENT } else { TEXT };
                        window.paint_quad(fill(bounds, rgb(color)));
                    }
                }
                view.update(cx, |this, _| {
                    this.editing.painted.insert(node, (layout, offsets))
                });
            },
        )
        .absolute()
        .size_full()
    }

    /// Connects the platform's text input to this view while the document has focus.
    pub(super) fn input_layer(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        let focus = self.focus.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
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

    fn input_position(&self, i: usize) -> Option<(Point<Pixels>, Pixels)> {
        let (layout, offsets) = self.editing.painted.get(&self.editing.caret?.node)?;
        let i = match self.editing.composition {
            Some(_) => i,
            None => offsets.shown(i),
        };
        Some((layout.position_for_index(i)?, layout.line_height()))
    }
}

fn selection_bounds(layout: &TextLayout, range: Range<usize>) -> Vec<Bounds<Pixels>> {
    let (Some(from), Some(to)) = (
        layout.position_for_index(range.start),
        layout.position_for_index(range.end),
    ) else {
        return Vec::new();
    };
    let height = layout.line_height();
    let (left, right) = (layout.bounds().left(), layout.bounds().right());
    let mut lines = Vec::new();
    let mut y = from.y;
    // Half a line of tolerance: line positions are sums of rounded heights.
    while y < to.y + height * 0.5 {
        let start = if y == from.y { from.x } else { left };
        let end = if y + height * 0.5 > to.y { to.x } else { right };
        lines.push(Bounds::from_corners(
            point(start, y),
            point(end, y + height),
        ));
        y += height;
    }
    lines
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
            _ => caret.range(),
        };
        Some(UTF16Selection {
            range: to_utf16(&text, range.start)..to_utf16(&text, range.end),
            reversed: self.editing.composition.is_none() && caret.head < caret.anchor,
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
        if let Some(target) = self.input_target(range) {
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
        let Some(target) = self.input_target(range) else {
            return;
        };
        self.editing.composition = None;
        let text = storable(new_text);
        if text.is_empty() {
            return self.replace(target, "", cx);
        }
        if let Some(caret) = &mut self.editing.caret {
            (caret.anchor, caret.head) = (target.start, target.end);
        }
        let selected = match selected {
            Some(s) => from_utf16(&text, s.start)..from_utf16(&text, s.end),
            None => text.len()..text.len(),
        };
        self.editing.composition = Some(Composition { text, selected });
        self.blocks.remeasure();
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
        let (at, height) = self.input_position(from_utf16(&text, range.start))?;
        Some(Bounds::new(at, size(px(1.), height)))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let (text, marked) = self.input_text()?;
        let (layout, offsets) = self.editing.painted.get(&self.editing.caret?.node)?;
        let i = index_at(layout, position);
        let i = if marked.is_some() {
            i
        } else {
            offsets.paragraph(i)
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
