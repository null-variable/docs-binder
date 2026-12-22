//! Window content: the document, and the pending suggestions beside it.

mod editing;
pub(crate) mod fonts;
mod run_text;

use std::{collections::BTreeSet, ops::Range, sync::Arc};

use editing::{Editing, Motion, Offsets, all_on, formats_in, size_of};
use engine::{ChangeStatus, CommitError, Origin, Store};
use fonts::Fonts;
use gpui::{
    AnyElement, AvailableSpace, Bounds, ClickEvent, Context, Div, FocusHandle, FontStyle,
    FontWeight, HighlightStyle, IntoElement, ListAlignment, ListState, MouseButton, MouseDownEvent,
    MouseUpEvent, Pixels, Point, PromptLevel, Render, Role, SharedString, Size, Stateful,
    StrikethroughStyle, StyledText, Toggled, UnderlineStyle, Window, canvas, combine_highlights,
    div, list, point, prelude::*, px, rgb, uniform_list,
};
use model::{
    Align, Block, CharFormat, Document, Inline, LineSpacing, NodeId, Op, Paragraph, RunFormat,
    Styles,
};
use run_text::RunText;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    AlignCenter, AlignJustify, AlignLeft, AlignRight, Backspace, Bold, CopyText, Cut, Delete,
    DoubleSpacing, Down, FocusNext, FocusPrevious, IndentLess, IndentMore, InsertTab, Italic,
    LargerText, Left, LineBreak, LineEnd, LineStart, NewParagraph, OneAndHalfSpacing, Paste, Redo,
    Right, SaveCopy, SelectAll, SelectDown, SelectLeft, SelectLineEnd, SelectLineStart,
    SelectRight, SelectUp, SharedSession, SingleSpacing, SmallerText, SpaceAfter, SpaceBefore,
    Strikethrough, Underline, Undo, Up, lock,
};

const SURFACE: u32 = 0xffffff;
const CANVAS: u32 = 0xf4f4f2;
const LINE: u32 = 0xe8e7e4;
const TEXT: u32 = 0x1c1b19;
const MUTED: u32 = 0x6f6c66;
const ACCENT: u32 = 0x2563eb;
const ACCENT_SOFT: u32 = 0xe5edff;
/// Text colors on offer, dark enough to read on white paper.
const COLORS: [(&str, &str, u32); 4] = [
    ("color-black", "Black text", 0x000000),
    ("color-red", "Red text", 0xc00000),
    ("color-blue", "Blue text", 0x1f4e9e),
    ("color-green", "Green text", 0x2e7d32),
];
const AI: u32 = 0x7c3aed;
const AI_SOFT: u32 = 0xf4efff;
const RED: u32 = 0xc2261d;

#[derive(Debug, Clone, PartialEq)]
struct Diff {
    before: String,
    removed: String,
    added: String,
    after: String,
}

impl Diff {
    /// One changed region between the common start and the common end, in whole words:
    /// `412 → 438` is readable, `12 → 38` is not.
    fn new(old: &str, new: &str) -> Self {
        let old: Vec<&str> = old.split_word_bounds().collect();
        let new: Vec<&str> = new.split_word_bounds().collect();
        let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let end = old[start..]
            .iter()
            .rev()
            .zip(new[start..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        Self {
            before: old[..start].concat(),
            removed: old[start..old.len() - end].concat(),
            added: new[start..new.len() - end].concat(),
            after: old[old.len() - end..].concat(),
        }
    }
}

struct Change {
    id: u64,
    author: SharedString,
    description: SharedString,
    /// The error when the change no longer applies.
    edits: Result<Vec<(NodeId, Diff)>, SharedString>,
    /// Format and paragraph changes in words. Empty when the change no longer applies.
    notes: Vec<SharedString>,
}

/// What an op does to `document` besides changing text.
fn describe(document: &Document, op: &Op) -> Option<SharedString> {
    const SHOWN: usize = 40;
    match op {
        Op::SplitParagraph { .. } => return Some("Adds a paragraph".into()),
        Op::MergeParagraphs { .. } => return Some("Removes a paragraph".into()),
        _ => {}
    }
    let text = document.paragraph(op.nodes()[0])?.text();
    let (part, values) = match op {
        Op::Format { range, changes, .. } => {
            let part: Vec<&str> = text.graphemes(true).collect();
            let switch = |value: Option<bool>, on, off| {
                value.map(|v| String::from(if v { on } else { off }))
            };
            let values = [
                switch(changes.bold, "bold", "not bold"),
                switch(changes.italic, "italic", "not italic"),
                switch(changes.underline, "underlined", "not underlined"),
                switch(changes.strike, "struck through", "not struck through"),
                changes.color.map(|c| format!("color #{c:06X}")),
                changes.half_points.map(|v| format!("{} pt", v as f32 / 2.)),
                changes.latin_font.as_ref().map(|f| format!("font {f}")),
                changes
                    .east_asian_font
                    .as_ref()
                    .map(|f| format!("Korean font {f}")),
            ];
            let part = part.get(range.clone())?.to_vec();
            (part, values.into_iter().flatten().collect::<Vec<_>>())
        }
        Op::FormatParagraph { format, .. } => {
            let old = document.paragraph(op.nodes()[0])?.format;
            let points = |twips: u32| twips as f32 / 20.;
            let length = |name, new: Option<u32>, old| {
                let new = new.filter(|_| new != old);
                new.map(|v| format!("{name} {} pt", points(v)))
            };
            let align = format.align.filter(|_| format.align != old.align);
            let first_line = format
                .first_line
                .filter(|_| format.first_line != old.first_line);
            let spacing = format.line_spacing;
            let spacing = spacing.filter(|_| spacing != old.line_spacing);
            let values = [
                align.map(|align| match align {
                    Align::Left => "aligned left".into(),
                    Align::Center => "centered".into(),
                    Align::Right => "aligned right".into(),
                    Align::Justify => "justified".into(),
                }),
                length("space before", format.space_before, old.space_before),
                length("space after", format.space_after, old.space_after),
                length("left indent", format.indent_left, old.indent_left),
                length("right indent", format.indent_right, old.indent_right),
                first_line.map(|v| {
                    let kind = if v < 0 { "hanging" } else { "indent" };
                    format!("first line {kind} {} pt", points(v.unsigned_abs()))
                }),
                spacing.map(|v| match v {
                    LineSpacing::Multiple(v) => format!("line spacing {}", v as f32 / 240.),
                    LineSpacing::AtLeast(v) => format!("line spacing at least {} pt", points(v)),
                    LineSpacing::Exactly(v) => format!("line spacing {} pt", points(v)),
                }),
            ];
            let values: Vec<String> = values.into_iter().flatten().collect();
            if values.is_empty() {
                return None;
            }
            (text.graphemes(true).collect(), values)
        }
        _ => return None,
    };
    let more = if part.len() > SHOWN { "…" } else { "" };
    let part = part[..part.len().min(SHOWN)].concat();
    Some(format!("“{part}{more}”: {}", values.join(", ")).into())
}

fn notes(current: &Document, ops: &[Op]) -> Vec<SharedString> {
    // Each op counts characters in what the ops before it left.
    let mut document = current.clone();
    let mut out = Vec::new();
    for op in ops {
        out.extend(describe(&document, op));
        if document.apply(op.clone()).is_err() {
            return Vec::new();
        }
    }
    out
}

fn pending(store: &Store) -> Vec<Change> {
    let current = store.snapshot();
    store
        .change_sets()
        .iter()
        .filter(|(_, c)| c.status == ChangeStatus::Pending)
        .map(|(&id, c)| Change {
            id,
            author: match &c.transaction.origin {
                Origin::Mcp { client } if !client.is_empty() => client.clone().into(),
                _ => "AI".into(),
            },
            description: c.description.clone().into(),
            notes: match store.preview(id) {
                Ok(_) => notes(&current, &c.transaction.ops),
                Err(_) => Vec::new(),
            },
            edits: match store.preview(id) {
                Ok(next) => {
                    let nodes: BTreeSet<NodeId> =
                        c.transaction.ops.iter().flat_map(Op::nodes).collect();
                    // Added and removed paragraphs are in only one of the two.
                    let text =
                        |d: &Document, n| d.paragraph(n).map(Paragraph::text).unwrap_or_default();
                    Ok(nodes
                        .into_iter()
                        .map(|n| (n, Diff::new(&text(&current, n), &text(&next, n))))
                        .filter(|(_, d)| d.removed != d.added)
                        .collect())
                }
                Err(CommitError::Conflict { .. }) => {
                    Err("The text changed after this suggestion was made.".into())
                }
                Err(e) => Err(e.to_string().into()),
            },
        })
        .collect()
}

pub struct DocumentView {
    session: SharedSession,
    id: u64,
    document: Arc<Document>,
    changes: Vec<Change>,
    modified: bool,
    message: Option<SharedString>,
    // shortcut: a table is one list item, split it by rows when large tables scroll slowly
    blocks: ListState,
    focus: FocusHandle,
    editing: Editing,
    /// The list of fonts in the format bar is open.
    choosing_font: bool,
}

impl DocumentView {
    pub fn new(
        session: SharedSession,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut document = Arc::new(Document {
            version: 0,
            blocks: Vec::new(),
            styles: Arc::default(),
        });
        if let Ok(open) = lock(&session).document(id) {
            document = open.store.snapshot();
            let name = open.path.file_name().unwrap_or_default().to_string_lossy();
            window.set_window_title(&name);
        }
        cx.on_release(|this, _| {
            lock(&this.session).documents.remove(&this.id);
        })
        .detach();
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |this, cx| this.may_close(window, cx))
                .unwrap_or(true)
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // A card's button disappears with the card, and shortcuts need a focused element.
        cx.on_focus_lost(window, |this, window, cx| window.focus(&this.focus, cx))
            .detach();
        let mut this = Self {
            session,
            id,
            blocks: ListState::new(document.blocks.len(), ListAlignment::Top, px(600.)),
            document,
            changes: Vec::new(),
            modified: false,
            message: None,
            focus,
            editing: Editing::default(),
            choosing_font: false,
        };
        this.refresh(cx);
        this
    }

    /// Takes over the current state of the document from the session.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Ok(open) = lock(&self.session).document(self.id) {
            let old = std::mem::replace(&mut self.document, open.store.snapshot());
            let (old, new) = (&old.blocks, &self.document.blocks);
            if old.len() != new.len() {
                // Tell the list where blocks came or went, so that it keeps its scroll position.
                let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
                let end = old[start..]
                    .iter()
                    .rev()
                    .zip(new[start..].iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count();
                self.blocks
                    .splice(start..old.len() - end, new.len() - end - start);
            }
            self.changes = pending(&open.store);
            self.modified = open.is_modified();
        }
        self.repair_caret();
        self.blocks.remeasure();
        cx.notify();
    }

    fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.finish_composition(cx);
        self.refresh(cx);
        if !self.modified {
            return true;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "Close without saving?",
            Some("The changes to this document are not saved."),
            &["Close Without Saving", "Cancel"],
            cx,
        );
        window
            .spawn(cx, async move |cx| {
                if answer.await == Ok(0) {
                    // Fails only when the window is already gone.
                    let _ = cx.update(|window, _| window.remove_window());
                }
            })
            .detach();
        false
    }

    /// Runs an edit, shows its error if any, and returns whether it succeeded.
    fn edit<T>(
        &mut self,
        cx: &mut Context<Self>,
        run: impl FnOnce(&mut Store) -> Result<T, CommitError>,
    ) -> bool {
        let result = match lock(&self.session).document(self.id) {
            Ok(open) => run(&mut open.store).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        self.message = result.err().map(Into::into);
        self.refresh(cx);
        self.message.is_none()
    }

    fn accept_all(&mut self, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        let ids: Vec<u64> = self
            .changes
            .iter()
            .filter(|c| c.edits.is_ok())
            .map(|c| c.id)
            .collect();
        self.edit(cx, |store| {
            // A conflict leaves only its own change set pending.
            let results: Vec<_> = ids.into_iter().map(|id| store.accept(id)).collect();
            results.into_iter().collect::<Result<Vec<_>, _>>()
        });
    }

    fn save_copy(&mut self, cx: &mut Context<Self>) {
        self.finish_composition(cx);
        let (session, id) = (self.session.clone(), self.id);
        let saved = cx
            .background_executor()
            .spawn(async move { lock(&session).save(id) });
        cx.spawn(async move |this, cx| {
            let message = match saved.await {
                Ok(path) => format!("Saved as {}", path.display()),
                Err(e) => format!("Not saved: {e}"),
            };
            // Fails only when the window is already gone.
            let _ = this.update(cx, |this, cx| {
                this.message = Some(message.into());
                this.refresh(cx);
            });
        })
        .detach();
    }

    fn block(&self, block: &Block, cx: &Context<Self>) -> AnyElement {
        match block {
            Block::Paragraph(p) => self.paragraph(p, cx).into_any_element(),
            Block::Table(t) => div()
                .w_full()
                .my(px(6.))
                .flex()
                .flex_col()
                .border_1()
                .border_color(rgb(MUTED))
                .children(t.rows.iter().map(|row| {
                    div().flex().children(row.cells.iter().map(|cell| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .px(px(8.))
                            .border_1()
                            .border_color(rgb(LINE))
                            .children(cell.blocks.iter().map(|b| self.block(b, cx)))
                    }))
                }))
                .into_any_element(),
        }
    }

    fn paragraph(&self, p: &Paragraph, cx: &Context<Self>) -> Div {
        let id = p.id;
        let composed = self.editing.composed(p);
        let source = composed.as_ref().unwrap_or(p);
        let (mut sizes, formats) = text_formats(&self.document.styles, source);
        let mut fonts = formats_in(&self.document, source, 0..source.text().len());
        let diff = self
            .changes
            .iter()
            .filter_map(|c| c.edits.as_ref().ok())
            .flatten()
            .find(|(node, _)| *node == p.id);
        let (text, offsets) = if let Some((range, composition)) = self.editing.composition_in(id) {
            let text = p.text();
            let shown = styled(
                &[
                    (&text[..range.start], Mark::None),
                    (&composition.text, Mark::Composing),
                    (&text[range.end..], Mark::None),
                ],
                formats,
            );
            let added = composition.text.len();
            (
                shown,
                Offsets {
                    hidden: range,
                    added,
                },
            )
        } else if let Some((_, d)) = diff {
            let at = d.before.len() + d.removed.len();
            let offsets = Offsets {
                hidden: at..at,
                added: d.added.len(),
            };
            let formats = formats
                .into_iter()
                .map(|(range, style)| (offsets.shown(range.start)..offsets.shown(range.end), style))
                .collect();
            for (at, _) in &mut sizes {
                *at = offsets.shown(*at);
            }
            for (range, _) in &mut fonts {
                *range = offsets.shown(range.start)..offsets.shown(range.end);
            }
            let shown = styled(
                &[
                    (&d.before, Mark::None),
                    (&d.removed, Mark::Removed),
                    (&d.added, Mark::Added),
                    (&d.after, Mark::None),
                ],
                formats,
            );
            (shown, offsets)
        } else {
            (
                styled(&[(&p.text(), Mark::None)], formats),
                Offsets::default(),
            )
        };
        let (text, highlights) = text;
        let layout = self.document.styles.layout(p);
        // A twip is 1/15 of a pixel.
        let pixels = |twips: Option<u32>| px(twips.unwrap_or(0) as f32 / 15.);
        let installed = cx.try_global::<Fonts>();
        let families = installed.map_or(Vec::new(), |f| f.families(&text, &fonts));
        let text = RunText::new(text, highlights, sizes, families, layout);
        div()
            .relative()
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    this.mouse_down(id, e, window, cx);
                }),
            )
            .child(self.caret_layer(id, text.layout().clone(), offsets, cx))
            .pt(pixels(layout.space_before))
            .pb(pixels(layout.space_after))
            .pl(pixels(layout.indent_left))
            .pr(pixels(layout.indent_right))
            .child(text)
    }

    /// The focusable area that takes text input and editing keys.
    fn editor(&self, cx: &Context<Self>) -> Stateful<Div> {
        macro_rules! motions {
            ($element:expr, $($action:ident => $motion:ident, $extend:literal;)*) => {
                $element$(.on_action(cx.listener(|this, _: &$action, _, cx| {
                    this.move_caret(Motion::$motion, $extend, cx);
                })))*
            };
        }
        let area = div()
            .id("document")
            .role(Role::Document)
            .key_context("Document")
            .track_focus(&self.focus)
            .tab_index(0)
            .relative()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    this.editing.selecting = false;
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    this.editing.selecting = false;
                    cx.notify();
                }),
            )
            .child(self.input_layer(cx));
        motions!(area,
            Left => Left, false;
            Right => Right, false;
            Up => Up, false;
            Down => Down, false;
            LineStart => LineStart, false;
            LineEnd => LineEnd, false;
            SelectLeft => Left, true;
            SelectRight => Right, true;
            SelectUp => Up, true;
            SelectDown => Down, true;
            SelectLineStart => LineStart, true;
            SelectLineEnd => LineEnd, true;
        )
        .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
        .on_action(cx.listener(|this, _: &Backspace, _, cx| this.delete(false, cx)))
        .on_action(cx.listener(|this, _: &Delete, _, cx| this.delete(true, cx)))
        .on_action(cx.listener(|this, _: &CopyText, _, cx| this.copy(false, cx)))
        .on_action(cx.listener(|this, _: &Cut, _, cx| this.copy(true, cx)))
        .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste_clipboard(cx)))
        .on_action(cx.listener(|this, _: &InsertTab, _, cx| this.insert("\t", cx)))
        .on_action(cx.listener(|this, _: &LineBreak, _, cx| this.insert("\n", cx)))
        .on_action(cx.listener(|this, _: &NewParagraph, _, cx| this.new_paragraph(cx)))
        .on_action(cx.listener(|this, _: &AlignLeft, _, cx| this.set_align(Align::Left, cx)))
        .on_action(cx.listener(|this, _: &AlignCenter, _, cx| this.set_align(Align::Center, cx)))
        .on_action(cx.listener(|this, _: &AlignRight, _, cx| this.set_align(Align::Right, cx)))
        .on_action(cx.listener(|this, _: &AlignJustify, _, cx| this.set_align(Align::Justify, cx)))
        .on_action(cx.listener(|this, _: &IndentMore, _, cx| this.step_indent(true, cx)))
        .on_action(cx.listener(|this, _: &IndentLess, _, cx| this.step_indent(false, cx)))
        .on_action(cx.listener(|this, _: &SingleSpacing, _, cx| this.set_line_spacing(240, cx)))
        .on_action(cx.listener(|this, _: &OneAndHalfSpacing, _, cx| this.set_line_spacing(360, cx)))
        .on_action(cx.listener(|this, _: &DoubleSpacing, _, cx| this.set_line_spacing(480, cx)))
        .on_action(cx.listener(|this, _: &SpaceBefore, _, cx| {
            this.toggle_space(|f| &mut f.space_before, cx)
        }))
        .on_action(
            cx.listener(|this, _: &SpaceAfter, _, cx| {
                this.toggle_space(|f| &mut f.space_after, cx)
            }),
        )
        .on_action(cx.listener(|this, _: &LargerText, _, cx| this.step_size(true, cx)))
        .on_action(cx.listener(|this, _: &SmallerText, _, cx| this.step_size(false, cx)))
        .on_action(cx.listener(|this, _: &Bold, _, cx| this.toggle_format(|f| &mut f.bold, cx)))
        .on_action(
            cx.listener(|this, _: &Strikethrough, _, cx| this.toggle_format(|f| &mut f.strike, cx)),
        )
        .on_action(cx.listener(|this, _: &Italic, _, cx| this.toggle_format(|f| &mut f.italic, cx)))
        .on_action(
            cx.listener(|this, _: &Underline, _, cx| this.toggle_format(|f| &mut f.underline, cx)),
        )
    }

    fn format_bar(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let formats = self.bar_formats()?;
        let tool = |id: &'static str, name: &'static str, label: Div| {
            div()
                .id(id)
                .debug_selector(|| id.into())
                .role(Role::Button)
                .aria_label(name)
                .tab_index(0)
                .w(px(28.))
                .h(px(24.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(SURFACE))
                .focus_visible(|s| s.border_color(rgb(ACCENT)))
                .cursor_pointer()
                .child(label)
        };
        let choice = |id, name, label, on| {
            tool(id, name, label)
                .aria_toggled(if on { Toggled::True } else { Toggled::False })
                .when(on, |s| {
                    s.border_color(rgb(ACCENT_SOFT))
                        .bg(rgb(ACCENT_SOFT))
                        .text_color(rgb(ACCENT))
                })
        };
        let item = |id, name, label, on, changes: CharFormat| {
            choice(id, name, label, on).on_click(cx.listener(
                move |this, _: &ClickEvent, window, cx| {
                    this.set_format(changes.clone(), cx);
                    // Typing goes on in the document.
                    window.focus(&this.focus, cx);
                },
            ))
        };
        let aligns = [
            ("align-left", "Align left", Align::Left),
            ("align-center", "Align center", Align::Center),
            ("align-right", "Align right", Align::Right),
            ("align-justify", "Justify", Align::Justify),
        ]
        .map(|(id, name, align)| {
            let on = self.is_aligned(align);
            let line = |width| {
                let color = if on { ACCENT } else { TEXT };
                div().w(px(width)).h(px(1.5)).bg(rgb(color))
            };
            let icon = div().w(px(14.)).flex().flex_col().gap(px(2.5));
            let icon = match align {
                Align::Left | Align::Justify => icon.items_start(),
                Align::Center => icon.items_center(),
                Align::Right => icon.items_end(),
            };
            let icon = icon.children(match align {
                Align::Justify => [14.; 4].map(line),
                _ => [14., 8., 14., 8.].map(line),
            });
            choice(id, name, icon, on).on_click(cx.listener(
                move |this, _: &ClickEvent, window, cx| {
                    this.set_align(align, cx);
                    window.focus(&this.focus, cx);
                },
            ))
        });
        let resize = |id, name, label, larger| {
            tool(id, name, label).on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.step_size(larger, cx);
                window.focus(&this.focus, cx);
            }))
        };
        let size = size_of(formats.first()?);
        let size = if formats.iter().all(|f| size_of(f) == size) {
            format!("{}", size as f32 / 2.)
        } else {
            "–".into()
        };
        type Field = fn(&mut CharFormat) -> &mut Option<bool>;
        let switch = |id, name, label, field: Field| {
            let on = all_on(&formats, field);
            let mut changes = CharFormat::default();
            *field(&mut changes) = Some(!on);
            item(id, name, label, on, changes)
        };
        let colors = COLORS.map(|(id, name, color)| {
            let on = formats.iter().all(|f| f.color.unwrap_or(0) == color);
            let changes = CharFormat {
                color: Some(color),
                ..CharFormat::default()
            };
            let dot = div().size(px(12.)).rounded_full().bg(rgb(color));
            item(id, name, dot, on, changes)
        });
        let installed = cx.try_global::<Fonts>().map_or(0, |f| f.0.len());
        let label = div().px(px(6.)).truncate().child(self.font_label());
        let font = tool("font", "Font", label)
            .w(px(120.))
            .justify_start()
            .aria_expanded(self.choosing_font)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.choosing_font = !this.choosing_font;
                cx.notify();
            }));
        let view = cx.entity();
        let choices = uniform_list("fonts", installed, move |range, _, cx| {
            let names = cx.global::<Fonts>().0[range].to_vec();
            let item = |name: SharedString| {
                let view = view.clone();
                div()
                    .id(name.clone())
                    .debug_selector(|| format!("font-{name}"))
                    .role(Role::Button)
                    .aria_label(name.clone())
                    .tab_index(0)
                    .w_full()
                    .h(px(24.))
                    .px(px(8.))
                    .truncate()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(ACCENT_SOFT)))
                    .focus_visible(|s| s.bg(rgb(ACCENT_SOFT)))
                    .child(name.clone())
                    .on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| {
                            this.set_format(fonts::choice(&name, cx), cx);
                            this.choosing_font = false;
                            window.focus(&this.focus, cx);
                        });
                    })
            };
            names.into_iter().map(item).collect()
        })
        .w(px(240.))
        .h(px(240.));
        let bar = div()
            .h(px(32.))
            .px(px(4.))
            .flex()
            .items_center()
            .gap(px(2.))
            .when(installed > 0, |bar| {
                bar.child(font)
                    .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(rgb(LINE)))
            })
            .child(resize(
                "size-smaller",
                "Smaller text",
                div().text_size(px(11.)).child("A"),
                false,
            ))
            .child(div().min_w(px(24.)).flex().justify_center().child(size))
            .child(resize(
                "size-larger",
                "Larger text",
                div().text_size(px(16.)).child("A"),
                true,
            ))
            .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(rgb(LINE)))
            .child(switch(
                "format-bold",
                "Bold",
                div().font_weight(FontWeight::BOLD).child("B"),
                |f| &mut f.bold,
            ))
            .child(switch(
                "format-italic",
                "Italic",
                div().italic().child("I"),
                |f| &mut f.italic,
            ))
            .child(switch(
                "format-underline",
                "Underline",
                div().underline().child("U"),
                |f| &mut f.underline,
            ))
            .child(switch(
                "format-strike",
                "Strikethrough",
                div().line_through().child("S"),
                |f| &mut f.strike,
            ))
            .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(rgb(LINE)))
            .children(colors)
            .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(rgb(LINE)))
            .children(aligns);
        let panel = || {
            div()
                .occlude()
                .rounded(px(10.))
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(LINE))
                .shadow_md()
        };
        let bar = div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(4.))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if this.choosing_font && event.keystroke.key == "escape" {
                    this.choosing_font = false;
                    window.focus(&this.focus, cx);
                    cx.notify();
                }
            }))
            .child(panel().child(bar))
            .when(self.choosing_font, |bar| bar.child(panel().child(choices)));
        // The list with its border and the gap above it.
        let list_height = if self.choosing_font { px(246.) } else { px(0.) };
        let view = cx.entity();
        // Placed once the text has its position in this frame, so it follows scrolling.
        let place = canvas(
            move |page, window, cx| {
                let mut bar = bar.into_any_element();
                let size = bar.layout_as_root(AvailableSpace::min_size(), window, cx);
                // Opening the list must not move the bar away from the pointer.
                let closed = gpui::size(size.width, size.height - list_height);
                let mut at = bar_origin(page, closed, &view.read(cx).selection_on_screen());
                let lowest = page.bottom() - px(4.) - size.height;
                at.y = at.y.min(lowest).max(page.top() + px(4.));
                bar.prepaint_at(at, window, cx);
                bar
            },
            |_, mut bar, window, cx| bar.paint(window, cx),
        );
        Some(place.absolute().top_0().left_0().size_full())
    }

    fn card(&self, change: &Change, cx: &mut Context<Self>) -> Div {
        let id = change.id;
        let mut card = div()
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .rounded(px(10.))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(LINE))
            .child(
                div()
                    .text_color(rgb(AI))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(change.author.clone()),
            );
        if !change.description.is_empty() {
            card = card.child(change.description.clone());
        }
        card = card.children(change.notes.iter().cloned());
        let mut buttons = div().flex().gap(px(6.));
        match &change.edits {
            Ok(edits) => {
                card = card.children(edits.iter().map(|(_, d)| {
                    let arrow = if d.removed.is_empty() || d.added.is_empty() {
                        ""
                    } else {
                        " → "
                    };
                    let (text, highlights) = styled(
                        &[
                            (&d.removed, Mark::Removed),
                            (arrow, Mark::None),
                            (&d.added, Mark::Added),
                        ],
                        Vec::new(),
                    );
                    div().child(StyledText::new(text).with_highlights(highlights))
                }));
                buttons = buttons.child(
                    button(("accept", id), "Apply", true)
                        .debug_selector(|| format!("accept-{id}"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.finish_composition(cx);
                            this.edit(cx, |store| store.accept(id));
                        })),
                );
            }
            Err(e) => card = card.child(div().text_color(rgb(RED)).child(e.clone())),
        }
        card.child(
            buttons.child(
                button(("reject", id), "Dismiss", false)
                    .debug_selector(|| format!("reject-{id}"))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.edit(cx, |store| store.reject(id));
                    })),
            ),
        )
    }
}

impl Render for DocumentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_window_edited(self.modified);
        self.editing.painted.clear();
        if self.bar_formats().is_none() {
            self.choosing_font = false;
        }
        let status = match &self.message {
            Some(message) => message.clone(),
            None if self.modified => "Not saved".into(),
            None => "".into(),
        };
        let bar =
            div()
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
                .child(button("undo", "Undo", false).on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| this.step(Store::undo, cx)),
                ))
                .child(
                    button("save", "Save a Copy", false)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.save_copy(cx))),
                );

        let editor = self.editor(cx).size_full().flex().justify_center().child(
            div()
                .w_full()
                .max_w(px(720.))
                .h_full()
                .px(px(56.))
                .bg(rgb(SURFACE))
                .child(
                    list(
                        self.blocks.clone(),
                        cx.processor(|this, i: usize, _, cx| match this.document.blocks.get(i) {
                            Some(block) => this.block(block, cx),
                            None => div().into_any_element(),
                        }),
                    )
                    .size_full()
                    .py(px(40.)),
                ),
        );

        // Beside the editor, not in it: keys pressed on a button must not edit the document.
        let page = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(editor)
            .children(self.format_bar(cx));

        let mut body = div().flex_1().min_h_0().flex().child(page);
        if !self.changes.is_empty() {
            let cards: Vec<Div> = self.changes.iter().map(|c| self.card(c, cx)).collect();
            let count = cards.len();
            body = body.child(
                div()
                    .id("suggestions")
                    .w(px(300.))
                    .flex_none()
                    .h_full()
                    .overflow_y_scroll()
                    .p(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(match count {
                                1 => "1 suggestion".to_owned(),
                                n => format!("{n} suggestions"),
                            })
                            .child(button("accept-all", "Apply All", false).on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.accept_all(cx)),
                            )),
                    )
                    .children(cards),
            );
        }

        div()
            .key_context("Window")
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
            .on_action(cx.listener(|this, _: &Undo, _, cx| this.step(Store::undo, cx)))
            .on_action(cx.listener(|this, _: &Redo, _, cx| this.step(Store::redo, cx)))
            .on_action(cx.listener(|this, _: &SaveCopy, _, cx| this.save_copy(cx)))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(CANVAS))
            .text_size(px(13.))
            .text_color(rgb(TEXT))
            .child(bar)
            .child(body)
    }
}

fn button(id: impl Into<gpui::ElementId>, label: &'static str, primary: bool) -> Stateful<Div> {
    let (background, color) = if primary {
        (TEXT, SURFACE)
    } else {
        (SURFACE, TEXT)
    };
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .flex_none()
        .px(px(10.))
        .py(px(4.))
        .rounded(px(7.))
        .border_1()
        .border_color(rgb(LINE))
        .focus_visible(|s| s.border_color(rgb(ACCENT)))
        .bg(rgb(background))
        .text_color(rgb(color))
        .cursor_pointer()
        .child(label)
}

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    None,
    Removed,
    Added,
    Composing,
}

type Highlights = Vec<(Range<usize>, HighlightStyle)>;

/// Text sizes in pixels with the offset each starts at, and the formatting of the text.
fn text_formats(styles: &Styles, p: &Paragraph) -> (Vec<(usize, f32)>, Highlights) {
    // 10 pt is what the format means when no size is given; a point is 4/3 pixels.
    let pixels = |half_points: Option<_>| half_points.unwrap_or(20) as f32 * 2. / 3.;
    let style = p.style.as_deref();
    let mut highlights = Vec::new();
    let mut sizes: Vec<(usize, f32)> = Vec::new();
    // An empty paragraph is as high as the text that would be typed there.
    let mut empty = styles.resolve(style, &RunFormat::default()).half_points;
    let mut at = 0;
    for inline in &p.inlines {
        let start = at;
        at += inline.len();
        let Inline::Text { format, .. } = inline else {
            continue;
        };
        let format = styles.resolve(style, format);
        empty = format.half_points;
        let size = pixels(format.half_points);
        if start < at && sizes.last().is_none_or(|(_, last)| *last != size) {
            sizes.push((if sizes.is_empty() { 0 } else { start }, size));
        }
        let line = |on: Option<bool>| on == Some(true);
        let highlight = HighlightStyle {
            color: format.color.filter(|c| readable(*c)).map(|c| rgb(c).into()),
            font_weight: line(format.bold).then_some(FontWeight::BOLD),
            font_style: line(format.italic).then_some(FontStyle::Italic),
            underline: line(format.underline).then(|| UnderlineStyle {
                thickness: px(1.),
                ..Default::default()
            }),
            strikethrough: line(format.strike).then(|| StrikethroughStyle {
                thickness: px(1.),
                ..Default::default()
            }),
            ..Default::default()
        };
        if start < at && highlight != HighlightStyle::default() {
            highlights.push((start..at, highlight));
        }
    }
    if sizes.is_empty() {
        sizes.push((0, pixels(empty)));
    }
    (sizes, highlights)
}

/// Where the format bar goes: above the selected lines, below them when there is no room, and
/// at the top of the page when they fill it. It starts at their left edge, which stays in place
/// while the text changes size.
fn bar_origin(
    page: Bounds<Pixels>,
    bar: Size<Pixels>,
    selection: &[Bounds<Pixels>],
) -> Point<Pixels> {
    let gap = px(4.);
    let on_page = |b: &&Bounds<Pixels>| b.bottom() > page.top() && b.top() < page.bottom();
    let mut lines = selection.iter().filter(on_page);
    let Some(first) = lines.next() else {
        return page.origin + point(gap, gap);
    };
    let (top, bottom) = lines.fold((first.top(), first.bottom()), |(top, bottom), line| {
        (top.min(line.top()), bottom.max(line.bottom()))
    });
    let above = top - gap - bar.height;
    let below = bottom + gap;
    let y = if above >= page.top() {
        above
    } else if below + bar.height <= page.bottom() {
        below
    } else {
        page.top() + gap
    };
    let x = first.left().min(page.right() - gap - bar.width);
    point(x.max(page.left() + gap), y)
}

/// Whether text in this color shows on white paper.
// shortcut: light text falls back to the normal color, drop this when shading behind text is drawn
fn readable(color: u32) -> bool {
    let [_, r, g, b] = color.to_be_bytes().map(u32::from);
    r * 299 + g * 587 + b * 114 < 200_000
}

/// Text with its formatting, and marks drawn over it.
fn styled(parts: &[(&str, Mark)], formats: Highlights) -> (String, Highlights) {
    let mut text = String::new();
    let mut highlights = Vec::new();
    for &(part, mark) in parts {
        let start = text.len();
        text.push_str(part);
        if part.is_empty() || mark == Mark::None {
            continue;
        }
        let style = if mark == Mark::Removed {
            HighlightStyle {
                color: Some(rgb(RED).into()),
                strikethrough: Some(StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(rgb(RED).into()),
                }),
                ..Default::default()
            }
        } else if mark == Mark::Composing {
            HighlightStyle {
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(rgb(TEXT).into()),
                    wavy: false,
                }),
                ..Default::default()
            }
        } else {
            HighlightStyle {
                color: Some(rgb(AI).into()),
                background_color: Some(rgb(AI_SOFT).into()),
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(rgb(AI).into()),
                    wavy: false,
                }),
                ..Default::default()
            }
        };
        highlights.push((start..text.len(), style));
    }
    (text, combine_highlights(formats, highlights).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use commands::{OpenDocument, Session};
    use engine::Transaction;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use std::{
        io::{Cursor, Write},
        sync::Mutex,
    };
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn diff_keeps_common_ends_and_whole_words() {
        let diff = |old, new| {
            let d = Diff::new(old, new);
            [d.before, d.removed, d.added, d.after]
        };
        assert_eq!(
            diff("총 412건임", "총 438건임"),
            ["총 ", "412건임", "438건임", ""]
        );
        assert_eq!(diff("a a", "a a a"), ["a a", "", " a", ""]);
        assert_eq!(diff("e", "e\u{301}"), ["", "e", "e\u{301}", ""]);
    }

    #[test]
    fn the_format_bar_keeps_off_the_selection() {
        let area = |x, y, w, h| Bounds::new(point(px(x), px(y)), gpui::size(px(w), px(h)));
        let page = area(0., 40., 500., 400.);
        let place = |selection: &[Bounds<Pixels>]| {
            let at = bar_origin(page, gpui::size(px(200.), px(30.)), selection);
            (f32::from(at.x), f32::from(at.y))
        };
        assert_eq!(place(&[area(60., 200., 50., 20.)]), (60., 166.));
        assert_eq!(place(&[area(450., 200., 9., 20.)]), (296., 166.));
        let two = [area(60., 50., 90., 20.), area(50., 70., 9., 20.)];
        assert_eq!(place(&two), (60., 94.));
        // Lines scrolled off the page do not count.
        let scrolled = [area(60., 0., 90., 20.), area(50., 200., 9., 20.)];
        assert_eq!(place(&scrolled), (50., 166.));
        assert_eq!(place(&[area(50., 0., 90., 600.)]), (50., 44.));
        assert_eq!(place(&[]), (4., 44.));
    }

    #[test]
    fn formats_follow_runs() {
        let bold = model::CharFormat {
            bold: Some(true),
            color: Some(0xffffff),
            half_points: Some(48),
            ..Default::default()
        };
        let mut styles = Styles::default();
        styles.runs.insert(7, bold);
        let text = |text: &str, source| Inline::Text {
            text: text.into(),
            format: RunFormat {
                source,
                ..Default::default()
            },
        };
        let mut p = Paragraph {
            id: NodeId(1),
            style: None,
            inlines: vec![text("a", None), text("한", Some(7..8))],
            source: 0..0,
            parent: 0,
            ends_section: false,
            format: Default::default(),
        };
        // White text is not drawn white, because the shading behind it is not drawn yet.
        let highlight = HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        };
        let sizes = vec![(0, 40. / 3.), (1, 32.)];
        assert_eq!(text_formats(&styles, &p), (sizes, vec![(1..4, highlight)]));
        // Text typed after a bold run is bold, which is also what a composition shows.
        p.inlines = p.replaced(2..2, "글").unwrap();
        assert_eq!(text_formats(&styles, &p).1, [(1..7, highlight)]);
    }

    fn session(dir: &std::path::Path) -> SharedSession {
        session_with(dir, "<w:p><w:r><w:t>one</w:t></w:r></w:p>")
    }

    fn session_with(dir: &std::path::Path, body: &str) -> SharedSession {
        let document = format!("<w:document><w:body>{body}</w:body></w:document>");
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in [
            (
                "_rels/.rels",
                r#"<Relationships><Relationship Type="x/officeDocument" Target="word/document.xml"/></Relationships>"#,
            ),
            ("word/document.xml", document.as_str()),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        let path = dir.join("a.docx");
        std::fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
        let mut session = Session::new(Origin::User, true);
        session.add(OpenDocument::read(path).unwrap());
        Arc::new(Mutex::new(session))
    }

    fn propose(session: &SharedSession, text: &str) {
        let mut session = lock(session);
        let store = &mut session.document(1).unwrap().store;
        let node = store.snapshot().paragraphs()[0].id;
        let tx = Transaction {
            ops: vec![Op::ReplaceText {
                node,
                range: 0..3,
                text: text.into(),
            }],
            origin: Origin::Mcp {
                client: "test".into(),
            },
            base_version: 0,
        };
        store.propose(String::new(), tx).unwrap();
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::default());
    }

    #[test]
    fn suggested_formats_are_told_in_words() {
        let dir = tempfile::tempdir().unwrap();
        let session = session(dir.path());
        let mut session = lock(&session);
        let store = &mut session.document(1).unwrap().store;
        let node = store.snapshot().paragraphs()[0].id;
        let changes = CharFormat {
            bold: Some(true),
            half_points: Some(21),
            ..CharFormat::default()
        };
        let ops = vec![
            Op::Format {
                node,
                range: 1..3,
                changes,
            },
            Op::FormatParagraph {
                node,
                format: model::ParagraphFormat {
                    align: Some(Align::Center),
                    first_line: Some(-360),
                    line_spacing: Some(LineSpacing::Multiple(360)),
                    ..Default::default()
                },
            },
        ];
        let tx = engine::Transaction {
            ops,
            origin: Origin::User,
            base_version: 0,
        };
        store.propose(String::new(), tx).unwrap();
        let change = &pending(store)[0];
        let layout = "“one”: centered, first line hanging 18 pt, line spacing 1.5";
        assert_eq!(change.notes, ["“ne”: bold, 10.5 pt", layout]);
        // Unchanged text is not shown as a text change.
        assert_eq!(change.edits, Ok(Vec::new()));

        let new_node = store.new_id();
        let ops = vec![
            Op::SplitParagraph {
                node,
                at: 3,
                new_node,
            },
            Op::ReplaceText {
                node: new_node,
                range: 0..0,
                text: "two".into(),
            },
            Op::ReplaceText {
                node,
                range: 0..3,
                text: String::new(),
            },
            Op::MergeParagraphs {
                node,
                next: new_node,
            },
        ];
        let tx = engine::Transaction {
            ops,
            origin: Origin::User,
            base_version: 0,
        };
        store.propose(String::new(), tx).unwrap();
        let change = &pending(store)[1];
        assert_eq!(change.notes, ["Adds a paragraph", "Removes a paragraph"]);
        let edits = change.edits.as_ref().unwrap();
        let shown: Vec<_> = edits
            .iter()
            .map(|(_, d)| (&*d.removed, &*d.added))
            .collect();
        assert_eq!(shown, [("one", ""), ("", "two")]);
    }

    #[gpui::test]
    fn user_decides_on_suggestions_and_unsaved_changes(cx: &mut TestAppContext) {
        cx.update(crate::bind_keys);
        let dir = tempfile::tempdir().unwrap();
        let session = session(dir.path());
        propose(&session, "two");
        propose(&session, "three");
        let (view, cx) =
            cx.add_window_view(|window, cx| DocumentView::new(session.clone(), 1, window, cx));
        let text = || {
            lock(&session)
                .document(1)
                .unwrap()
                .store
                .snapshot()
                .paragraphs()[0]
                .text()
        };

        assert_eq!(text(), "one");
        click(cx, "accept-1");
        assert_eq!(text(), "two");
        // The second suggestion was made for text that is gone now.
        assert!(cx.debug_bounds("accept-2").is_none());
        click(cx, "reject-2");
        view.read_with(cx, |view, _| assert!(view.changes.is_empty()));

        assert!(!cx.simulate_close());
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        cx.dispatch_action(Undo);
        assert_eq!(text(), "one");
        // Back at the content of the file, so there is nothing to lose.
        assert!(cx.simulate_close());
    }

    #[gpui::test]
    fn objects_can_be_deleted_but_not_cut(cx: &mut TestAppContext) {
        cx.update(crate::bind_keys);
        let dir = tempfile::tempdir().unwrap();
        let body = "<w:p><w:r><w:t>a</w:t><w:drawing/><w:t>b</w:t></w:r></w:p>";
        let session = session_with(dir.path(), body);
        let (view, cx) =
            cx.add_window_view(|window, cx| DocumentView::new(session.clone(), 1, window, cx));
        let text = || {
            let mut session = lock(&session);
            let document = session.document(1).unwrap().store.snapshot();
            document.paragraphs()[0].text()
        };
        cx.simulate_keystrokes("secondary-a secondary-x");
        assert_eq!(text(), "a\u{FFFC}b");
        view.read_with(cx, |view, _| assert!(view.message.is_some()));
        cx.simulate_keystrokes("backspace");
        assert_eq!(text(), "");
        view.read_with(cx, |view, _| assert!(view.message.is_none()));
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(text(), "a\u{FFFC}b");
        cx.simulate_keystrokes("left backspace");
        assert_eq!(text(), "ab");
    }

    #[gpui::test]
    fn selecting_past_the_page_scrolls_and_the_column_is_kept(cx: &mut TestAppContext) {
        cx.update(crate::bind_keys);
        let dir = tempfile::tempdir().unwrap();
        let paragraph = |text: &str| format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>");
        let mut body = ["abcdef", "a", "abcdef"].map(paragraph).concat();
        body.push_str(&paragraph("more").repeat(97));
        let session = session_with(dir.path(), &body);
        let (view, cx) =
            cx.add_window_view(|window, cx| DocumentView::new(session.clone(), 1, window, cx));
        cx.simulate_resize(gpui::size(px(800.), px(400.)));
        cx.run_until_parked();
        let copied = |cx: &mut VisualTestContext| {
            cx.simulate_keystrokes("secondary-c");
            cx.read_from_clipboard().and_then(|item| item.text())
        };

        // The column survives the short paragraph, and moving sideways sets a new one.
        cx.simulate_keystrokes("right right right right down down shift-right");
        assert_eq!(copied(cx).as_deref(), Some("e"));
        cx.simulate_keystrokes("left left up up shift-right");
        assert_eq!(copied(cx).as_deref(), Some("d"));

        let first = view.read_with(cx, |view, _| {
            let id = view.document.paragraphs()[0].id;
            view.editing.painted[&id].0.bounds()
        });
        let from = point(first.left(), first.center().y);
        let below = point(first.left() + px(200.), px(500.));
        let frames = |cx: &mut VisualTestContext, count| {
            for _ in 0..count {
                cx.update(|window, cx| window.simulate_next_frame(cx));
                cx.run_until_parked();
            }
        };
        let top = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                let top = view.blocks.logical_scroll_top();
                (top.item_ix, top.offset_in_item)
            })
        };
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(below, MouseButton::Left, Modifiers::default());
        frames(cx, 10);
        let scrolled = top(cx);
        assert!(scrolled.0 > 0, "{scrolled:?}");
        cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::default());
        frames(cx, 10);
        assert_eq!(top(cx), scrolled);
        let lines = copied(cx).unwrap().lines().count();
        assert!(lines > scrolled.0 && lines < 100, "{lines}");
    }

    #[gpui::test]
    fn typing_and_composing_edit_the_document(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        cx.update(crate::bind_keys);
        let dir = tempfile::tempdir().unwrap();
        let session = session(dir.path());
        propose(&session, "two");
        let (view, cx) =
            cx.add_window_view(|window, cx| DocumentView::new(session.clone(), 1, window, cx));
        let text = || {
            lock(&session)
                .document(1)
                .unwrap()
                .store
                .snapshot()
                .paragraphs()[0]
                .text()
        };
        let compose = |cx: &mut VisualTestContext, part: &str| {
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.replace_and_mark_text_in_range(None, part, None, window, cx);
                });
            });
        };

        // Typed characters undo as one group, one word at a time.
        cx.simulate_keystrokes("right right right space a b space c d");
        assert_eq!(text(), "one ab cd");
        view.read_with(cx, |view, _| assert!(view.changes[0].edits.is_err()));
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(text(), "one ab ");

        // Composed text reaches the document only when it is committed.
        for part in ["ㅎ", "하", "한"] {
            compose(cx, part);
            assert_eq!(text(), "one ab ");
        }
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.marked_text_range(window, cx), Some(7..8));
                view.replace_text_in_range(None, "한", window, cx);
                assert_eq!(view.marked_text_range(window, cx), None);
            });
        });
        assert_eq!(text(), "one ab 한");
        cx.simulate_keystrokes("backspace");
        assert_eq!(text(), "one ab ");
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(text(), "one ab 한");

        // Composing over a selection, then leaving it to another command, keeps the text.
        cx.simulate_keystrokes("secondary-a");
        compose(cx, "글");
        assert_eq!(text(), "one ab 한");
        cx.dispatch_action(SaveCopy);
        assert_eq!(text(), "글");

        // Paragraphs split and merge, and the caret follows through undo.
        let texts = || -> Vec<String> {
            let snapshot = lock(&session).document(1).unwrap().store.snapshot();
            snapshot.paragraphs().iter().map(|p| p.text()).collect()
        };
        cx.simulate_keystrokes("enter a");
        assert_eq!(texts(), ["글", "a"]);
        view.read_with(cx, |view, _| assert_eq!(view.blocks.item_count(), 2));
        cx.simulate_keystrokes("left backspace");
        assert_eq!(texts(), ["글a"]);
        view.read_with(cx, |view, _| assert_eq!(view.blocks.item_count(), 1));
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(texts(), ["글", "a"]);
        cx.simulate_keystrokes("secondary-z secondary-z");
        assert_eq!(texts(), ["글"]);
        cx.simulate_keystrokes("b left enter");
        assert_eq!(texts(), ["글", "b"]);
        cx.simulate_keystrokes("left delete");
        assert_eq!(texts(), ["글b"]);

        // Pasted lines become paragraphs, and a selection can cover several of them.
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("x\r\ny\nz".into()));
        cx.simulate_keystrokes("secondary-v");
        assert_eq!(texts(), ["글x", "y", "zb"]);
        cx.simulate_keystrokes("shift-left shift-left shift-left shift-left secondary-c");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("\ny\nz"));
        cx.simulate_keystrokes("q r");
        assert_eq!(texts(), ["글xqrb"]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(texts(), ["글x", "y", "zb"]);

        // Composing over all of it is one undo step as well.
        cx.simulate_keystrokes("secondary-a");
        compose(cx, "하");
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.replace_text_in_range(None, "한", window, cx);
            });
        });
        assert_eq!(texts(), ["한"]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(texts(), ["글x", "y", "zb"]);

        // Dragging selects across paragraphs, and only while the button is held.
        cx.run_until_parked();
        let ends = view.read_with(cx, |view, _| {
            let all = view.document.paragraphs();
            [all[0], all[2]].map(|p| view.editing.painted[&p.id].0.bounds())
        });
        let from = gpui::point(ends[0].left() + px(1.), ends[0].center().y);
        let to = gpui::point(ends[1].right() - px(1.), ends[1].center().y);
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(from, MouseButton::Left, Modifiers::default());
        cx.simulate_keystrokes("secondary-c");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("글x\ny\nzb"));

        cx.simulate_keystrokes("secondary-a backspace");
        assert_eq!(texts(), [""]);

        // Formats apply to the selection, or to what is typed next.
        let bold = || -> String {
            let d = lock(&session).document(1).unwrap().store.snapshot();
            let inlines = d.paragraphs()[0].inlines.clone();
            let bold = inlines.iter().filter_map(|i| match i {
                Inline::Text { text, format } => {
                    (d.styles.resolve(None, format).bold == Some(true)).then_some(text.as_str())
                }
                Inline::Opaque { .. } => None,
            });
            bold.collect()
        };
        cx.simulate_keystrokes("a b c shift-left secondary-b");
        assert_eq!(bold(), "c");
        cx.simulate_keystrokes("right d secondary-b e");
        assert_eq!((texts(), bold()), (vec!["abcde".into()], "cd".into()));
        cx.simulate_keystrokes("secondary-a secondary-b");
        assert_eq!(bold(), "abcde");
        cx.simulate_keystrokes("secondary-b");
        assert_eq!(bold(), "");
        // Undo keeps the selection, so the next format covers the same text.
        cx.simulate_keystrokes("secondary-z secondary-z");
        assert_eq!(bold(), "cd");
        cx.simulate_keystrokes("secondary-b");
        assert_eq!(bold(), "abcde");
        cx.simulate_keystrokes("secondary-z right secondary-b");
        compose(cx, "하");
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.replace_text_in_range(None, "한", window, cx);
            });
        });
        assert_eq!((texts(), bold()), (vec!["abcde한".into()], "cd한".into()));

        // The bar is there for a selection, and typing goes on in the document after a click.
        assert!(cx.debug_bounds("format-bold").is_none());
        cx.simulate_keystrokes("secondary-a");
        click(cx, "format-bold");
        assert_eq!(bold(), "abcde한");
        click(cx, "format-bold");
        assert_eq!(bold(), "");
        cx.simulate_keystrokes("x");
        assert_eq!(texts(), ["x"]);
        assert!(cx.debug_bounds("format-bold").is_none());
        // It also shows a format chosen for the text typed next.
        cx.simulate_keystrokes("secondary-b");
        click(cx, "format-italic");
        view.read_with(cx, |view, _| {
            let formats = view.bar_formats().unwrap();
            assert!(all_on(&formats, |f| &mut f.bold) && all_on(&formats, |f| &mut f.italic));
        });
        cx.simulate_keystrokes("y");
        assert_eq!((texts(), bold()), (vec!["xy".into()], "y".into()));
        assert!(cx.debug_bounds("format-bold").is_none());

        // A color leaves the other formats alone, and each change is one undo step.
        let shown = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                let formats = view.bar_formats().unwrap();
                let struck = all_on(&formats, |f| &mut f.strike);
                let colors: Vec<_> = formats.iter().map(|f| f.color).collect();
                (struck, colors)
            })
        };
        cx.simulate_keystrokes("secondary-a secondary-shift-x");
        click(cx, "color-red");
        assert_eq!(shown(cx), (true, vec![Some(0xc00000); 2]));
        assert_eq!(bold(), "y");
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(shown(cx), (true, vec![None; 2]));
        click(cx, "format-strike");
        assert_eq!(shown(cx), (false, vec![None; 2]));

        // Each size takes its own step, in one undo step.
        let sizes = |cx: &mut VisualTestContext| -> Vec<u32> {
            view.read_with(cx, |view, _| {
                view.bar_formats().unwrap().iter().map(size_of).collect()
            })
        };
        cx.simulate_keystrokes("right shift-left");
        click(cx, "size-larger");
        cx.simulate_keystrokes("secondary->");
        assert_eq!(sizes(cx), [24]);
        cx.simulate_keystrokes("secondary-a");
        assert_eq!(sizes(cx), [20, 24]);
        cx.simulate_keystrokes("secondary->");
        assert_eq!(sizes(cx), [22, 28]);
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(sizes(cx), [20, 24]);
        click(cx, "size-smaller");
        assert_eq!(sizes(cx), [18, 22]);
        // At the caret the steps add up for the text typed next.
        cx.simulate_keystrokes("right secondary-> secondary-> z shift-left");
        assert_eq!((texts(), sizes(cx)), (vec!["xyz".into()], vec![28]));

        // Alignment covers whole paragraphs, needs no selection, and is one undo step.
        let aligns = || -> Vec<Align> {
            let d = lock(&session).document(1).unwrap().store.snapshot();
            let all = d.paragraphs().into_iter();
            all.map(|p| d.styles.layout(p).align.unwrap_or_default())
                .collect()
        };
        cx.simulate_keystrokes("right secondary-e enter w");
        assert_eq!(aligns(), [Align::Center; 2]);
        cx.simulate_keystrokes("secondary-r");
        assert_eq!(aligns(), [Align::Center, Align::Right]);
        cx.simulate_keystrokes("secondary-j");
        assert_eq!(aligns(), [Align::Center, Align::Justify]);
        cx.simulate_keystrokes("shift-up");
        click(cx, "align-left");
        assert_eq!(aligns(), [Align::Left; 2]);
        view.read_with(cx, |view, _| assert!(view.is_aligned(Align::Left)));
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(aligns(), [Align::Center, Align::Justify]);
        assert_eq!(texts(), ["xyz", "w"]);

        let layouts = || -> Vec<_> {
            let d = lock(&session).document(1).unwrap().store.snapshot();
            let all = d.paragraphs().into_iter();
            all.map(|p| d.styles.layout(p)).collect()
        };
        cx.simulate_keystrokes("secondary-a secondary-] secondary-] secondary-[");
        cx.dispatch_action(OneAndHalfSpacing);
        cx.dispatch_action(SpaceAfter);
        for layout in layouts() {
            assert_eq!(layout.indent_left, Some(720));
            assert_eq!(layout.line_spacing, Some(LineSpacing::Multiple(360)));
            assert_eq!(layout.space_after, Some(240));
        }
        cx.dispatch_action(SpaceAfter);
        assert!(layouts().iter().all(|l| l.space_after == Some(0)));
        cx.simulate_keystrokes("secondary-z");
        assert!(layouts().iter().all(|l| l.space_after == Some(240)));
        // The alignment set before is kept.
        assert_eq!(aligns(), [Align::Center, Align::Justify]);

        let names = ["Arial", "Menlo"].map(SharedString::from).to_vec();
        cx.update(|_, cx| cx.set_global(Fonts(names)));
        cx.simulate_keystrokes("secondary-a");
        let closed = cx.debug_bounds("font").unwrap();
        click(cx, "font");
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("font").unwrap(), closed);
        cx.simulate_keystrokes("escape");
        assert!(cx.debug_bounds("font-Menlo").is_none());
        click(cx, "font");
        click(cx, "font-Menlo");
        let label = |cx: &mut VisualTestContext| view.read_with(cx, |v, _| v.font_label());
        assert_eq!(label(cx), "Menlo");
        cx.run_until_parked();
        assert!(cx.debug_bounds("font-Menlo").is_none());
        cx.simulate_keystrokes("secondary-z");
        assert_eq!(label(cx), "Font");
        assert_eq!(texts(), ["xyz", "w"]);
    }
}
