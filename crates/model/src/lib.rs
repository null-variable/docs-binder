//! Format-independent document model. Snapshots share unchanged blocks through `Arc`.

use std::{ops::Range, sync::Arc};

use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

/// Stands in for a visible object (image, field, ...) in paragraph text.
pub const OBJECT: char = '\u{FFFC}';

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(pub u64);

/// Byte range in the source part the node was parsed from.
pub type SourceSpan = Range<usize>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub version: u64,
    pub blocks: Vec<Arc<Block>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Paragraph(Paragraph),
    Table(Table),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paragraph {
    pub id: NodeId,
    pub style: Option<String>,
    pub inlines: Vec<Inline>,
    pub source: SourceSpan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub id: NodeId,
    /// Rows of cells; each cell holds blocks.
    pub rows: Vec<Vec<Vec<Arc<Block>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text {
        text: String,
        /// Source run whose formatting this text carries.
        format: Option<SourceSpan>,
    },
    /// Content the codec does not interpret, written back verbatim.
    Opaque { source: SourceSpan, visible: bool },
}

impl Inline {
    fn len(&self) -> usize {
        match self {
            Inline::Text { text, .. } => text.len(),
            Inline::Opaque { visible: true, .. } => OBJECT.len_utf8(),
            Inline::Opaque { visible: false, .. } => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Replaces a range of grapheme clusters. An empty range inserts, empty text deletes.
    ReplaceText {
        node: NodeId,
        range: Range<usize>,
        text: String,
    },
    /// Restores exact paragraph content. This is the inverse of every text edit.
    SetInlines { node: NodeId, inlines: Vec<Inline> },
}

impl Op {
    pub fn node(&self) -> NodeId {
        match self {
            Op::ReplaceText { node, .. } | Op::SetInlines { node, .. } => *node,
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
    #[error("the range contains an object that text editing would destroy")]
    ObjectInRange,
}

impl Document {
    /// Every paragraph in reading order, including those in table cells.
    pub fn paragraphs(&self) -> Vec<&Paragraph> {
        fn walk<'a>(blocks: &'a [Arc<Block>], out: &mut Vec<&'a Paragraph>) {
            for block in blocks {
                match &**block {
                    Block::Paragraph(p) => out.push(p),
                    Block::Table(t) => t.rows.iter().flatten().for_each(|cell| walk(cell, out)),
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

    /// Applies `op` and returns its inverse. On error the document is unchanged.
    pub fn apply(&mut self, op: Op) -> Result<Op, EditError> {
        let node = op.node();
        let current = self
            .paragraph(node)
            .ok_or(EditError::NoSuchParagraph(node))?;
        let next = match op {
            Op::ReplaceText { range, text, .. } => current.replaced(range, &text)?,
            Op::SetInlines { inlines, .. } => inlines,
        };
        let paragraph =
            paragraph_mut(&mut self.blocks, node).ok_or(EditError::NoSuchParagraph(node))?;
        let inlines = std::mem::replace(&mut paragraph.inlines, next);
        Ok(Op::SetInlines { node, inlines })
    }
}

impl Block {
    pub fn paragraph(&self, id: NodeId) -> Option<&Paragraph> {
        match self {
            Block::Paragraph(p) => (p.id == id).then_some(p),
            Block::Table(t) => t
                .rows
                .iter()
                .flatten()
                .flatten()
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
            .rows
            .iter_mut()
            .flatten()
            .find_map(|cell| paragraph_mut(cell, id)),
    }
}

impl Paragraph {
    pub fn text(&self) -> String {
        let mut out = String::new();
        for inline in &self.inlines {
            match inline {
                Inline::Text { text, .. } => out.push_str(text),
                Inline::Opaque { visible: true, .. } => out.push(OBJECT),
                Inline::Opaque { visible: false, .. } => {}
            }
        }
        out
    }

    fn replaced(&self, range: Range<usize>, new: &str) -> Result<Vec<Inline>, EditError> {
        let text = self.text();
        let bounds: Vec<usize> = text
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .chain([text.len()])
            .collect();
        if range.start > range.end || range.end >= bounds.len() {
            return Err(EditError::OutOfRange {
                start: range.start,
                end: range.end,
                len: bounds.len() - 1,
            });
        }
        let (start, end) = (bounds[range.start], bounds[range.end]);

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
        let host = if start < end {
            hosts(&at_start)
        } else {
            hosts(&|s| s.start < start && start <= s.end).or_else(|| hosts(&at_start))
        };

        let mut out = Vec::with_capacity(self.inlines.len() + 1);
        let mut pending = host.is_none() && !new.is_empty();
        let unformatted = || Inline::Text {
            text: new.to_owned(),
            format: None,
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
                Inline::Opaque { visible, .. } => {
                    if *visible && start < span.end && span.start < end {
                        return Err(EditError::ObjectInRange);
                    }
                    out.push(inline.clone());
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
            format: Some(format..format + 1),
        }
    }

    fn doc(inlines: Vec<Inline>) -> Document {
        let p = Paragraph {
            id: NodeId(1),
            style: None,
            inlines,
            source: 0..0,
        };
        Document {
            version: 0,
            blocks: vec![Arc::new(Block::Paragraph(p))],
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
    fn objects_survive_edits() {
        let image = Inline::Opaque {
            source: 9..10,
            visible: true,
        };
        let bookmark = Inline::Opaque {
            source: 7..8,
            visible: false,
        };
        let mut d = doc(vec![text("ab", 0), bookmark.clone(), text("c", 5), image]);
        let before = d.clone();
        assert_eq!(d.apply(replace(2..4, "")), Err(EditError::ObjectInRange));
        assert_eq!(d, before);
        d.apply(replace(0..3, "")).unwrap();
        assert_eq!(d.paragraph(NodeId(1)).unwrap().inlines[0], bookmark);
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
