//! Paragraph text whose runs differ in size; GPUI lays out a line in one size only.

use std::{cell::RefCell, ops::Range, rc::Rc};

use gpui::{
    App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId, HighlightStyle,
    InspectorElementId, LayoutId, Pixels, Point, ShapedLine, SharedString, Style, TextAlign,
    TextRun, TextStyle, Window, point, px, size,
};
use icu_segmenter::LineSegmenter;
use model::{Align, LineSpacing, ParagraphFormat};
use unicode_segmentation::UnicodeSegmentation;

/// Height of a single-spaced line for each unit of text size, about what common fonts ask for.
const LINE_HEIGHT: f32 = 1.3;

pub struct RunText {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    /// Text size in pixels from each offset on. The first offset is 0.
    sizes: Vec<(usize, f32)>,
    /// Font families of the parts that do not use the default one.
    families: Vec<(Range<usize>, SharedString)>,
    format: ParagraphFormat,
    layout: RunLayout,
}

/// Where the text was placed, shared with whoever draws the caret or handles the mouse.
#[derive(Clone, Default)]
pub struct RunLayout(Rc<RefCell<Placed>>);

#[derive(Default)]
struct Placed {
    lines: Vec<Line>,
    /// The width the lines were wrapped to, once they were.
    wrapped_to: Option<Option<Pixels>>,
    bounds: Bounds<Pixels>,
}

struct Line {
    range: Range<usize>,
    /// Distance from the top of the text.
    top: Pixels,
    /// Distance from the top of the line.
    baseline: Pixels,
    height: Pixels,
    /// The part of `left` that comes from the first-line indent.
    indent: Pixels,
    /// Where the text starts, from its indent and alignment.
    left: Pixels,
    /// The text goes on in the next line without a line break.
    wraps: bool,
    pieces: Vec<Piece>,
}

/// Text of one size within a line.
struct Piece {
    start: usize,
    x: Pixels,
    height: Pixels,
    shaped: ShapedLine,
}

impl Piece {
    /// Where the baseline is when the piece is painted with its own line height.
    fn baseline(&self) -> Pixels {
        (self.height - self.shaped.ascent - self.shaped.descent) / 2. + self.shaped.ascent
    }

    fn closest_index(&self, x: Pixels) -> usize {
        let x = x - self.x;
        let index = self.shaped.closest_index_for_x(x);
        // GPUI returns the end anywhere in the last glyph, even in its first half.
        let last = self.shaped.runs.iter().flat_map(|r| r.glyphs.iter()).last();
        let index = match last {
            Some(g) if index == self.shaped.len() && x - g.position.x < self.shaped.width() - x => {
                g.index
            }
            _ => index,
        };
        self.start + index
    }
}

impl Line {
    fn x(&self, index: usize) -> Pixels {
        let piece = self.pieces.iter().rev().find(|p| p.start <= index);
        self.left + piece.map_or(px(0.), |p| p.x + p.shaped.x_for_index(index - p.start))
    }

    /// Widens the spaces in `ink`, the line without the spaces at its end, by `room` in all.
    // shortcut: underlines are not drawn in the added space, paint them here when it bothers users
    fn stretch(&mut self, ink: &str, room: Pixels) {
        let spaces: Vec<usize> = ink
            .match_indices(' ')
            .map(|(i, _)| self.range.start + i + 1)
            .collect();
        if spaces.is_empty() {
            return;
        }
        let gap = room / spaces.len() as f32;
        let mut pieces = Vec::new();
        for mut piece in self.pieces.drain(..) {
            let end = piece.start + piece.shaped.len();
            let before = spaces.partition_point(|at| *at <= piece.start);
            piece.x += gap * before as f32;
            for at in spaces[before..].iter().filter(|at| **at < end) {
                let (left, right) = piece.shaped.split_at(at - piece.start);
                let next = Piece {
                    start: *at,
                    x: piece.x + left.width() + gap,
                    height: piece.height,
                    shaped: right,
                };
                piece.shaped = left;
                pieces.push(std::mem::replace(&mut piece, next));
            }
            pieces.push(piece);
        }
        self.pieces = pieces;
    }
}

impl RunLayout {
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().bounds
    }

    /// The caret before the character at `index`, as high as its line.
    pub fn caret(&self, index: usize) -> Option<Bounds<Pixels>> {
        let placed = self.0.borrow();
        let line = &placed.lines[placed.line_of(index)?];
        let bounds = placed.bounds;
        // Spaces at the end of a wrapped line may reach past the edge.
        let x = (bounds.left() + line.x(index)).min(bounds.right());
        let at = point(x, bounds.top() + line.top);
        Some(Bounds::new(at, size(px(1.5), line.height)))
    }

    /// The part of the text on the same line as `index`.
    pub fn line(&self, index: usize) -> Option<Range<usize>> {
        let placed = self.0.borrow();
        Some(placed.lines[placed.line_of(index)?].range.clone())
    }

    /// The character boundary closest to `position`.
    pub fn index_at(&self, position: Point<Pixels>) -> usize {
        let placed = self.0.borrow();
        let at = position - placed.bounds.origin;
        let line = placed.lines.iter().find(|l| at.y < l.top + l.height);
        let Some(line) = line.or(placed.lines.last()) else {
            return 0;
        };
        let x = at.x - line.left;
        let piece = line.pieces.iter().rev().find(|p| p.x <= x);
        piece
            .or(line.pieces.first())
            .map_or(line.range.start, |p| p.closest_index(x))
    }

    /// One rectangle for each line that `range` touches.
    pub fn selection(&self, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        let (Some(from), Some(to)) = (self.caret(range.start), self.caret(range.end)) else {
            return Vec::new();
        };
        let placed = self.0.borrow();
        let (Some(first), Some(last)) = (placed.line_of(range.start), placed.line_of(range.end))
        else {
            return Vec::new();
        };
        let bounds = placed.bounds;
        (first..=last)
            .map(|i| {
                let line = &placed.lines[i];
                let left = if i == first {
                    from.left()
                } else {
                    bounds.left() + line.left
                };
                let right = if i == last { to.left() } else { bounds.right() };
                let top = bounds.top() + line.top;
                Bounds::from_corners(point(left, top), point(right, top + line.height))
            })
            .collect()
    }
}

impl Placed {
    /// The end of a wrapped line counts as the start of the next one.
    fn line_of(&self, index: usize) -> Option<usize> {
        self.lines.iter().rposition(|l| l.range.start <= index)
    }
}

impl RunText {
    pub fn new(
        text: String,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        sizes: Vec<(usize, f32)>,
        families: Vec<(Range<usize>, SharedString)>,
        format: ParagraphFormat,
    ) -> Self {
        Self {
            text: text.into(),
            highlights,
            sizes,
            families,
            format,
            layout: RunLayout::default(),
        }
    }

    pub fn layout(&self) -> &RunLayout {
        &self.layout
    }

    /// The text cut wherever its formatting or size changes, without line breaks.
    fn runs(&self, style: &TextStyle) -> Vec<(usize, f32, TextRun)> {
        let mut cuts: Vec<usize> = self.sizes.iter().map(|(at, _)| *at).collect();
        cuts.extend(self.highlights.iter().flat_map(|(r, _)| [r.start, r.end]));
        cuts.extend(self.families.iter().flat_map(|(r, _)| [r.start, r.end]));
        cuts.extend(self.text.match_indices('\n').flat_map(|(i, _)| [i, i + 1]));
        cuts.extend([0, self.text.len()]);
        cuts.sort_unstable();
        cuts.dedup();
        cuts.windows(2)
            .filter(|cut| &self.text[cut[0]..cut[1]] != "\n")
            .map(|cut| {
                let mut highlights = self.highlights.iter();
                let style = match highlights.find(|(r, _)| r.contains(&cut[0])) {
                    Some((_, highlight)) => style.clone().highlight(*highlight),
                    None => style.clone(),
                };
                let mut run = style.to_run(cut[1] - cut[0]);
                let mut families = self.families.iter();
                if let Some((_, family)) = families.find(|(r, _)| r.contains(&cut[0])) {
                    run.font.family = family.clone();
                }
                (cut[0], size_at(&self.sizes, cut[0]), run)
            })
            .collect()
    }
}

fn size_at(sizes: &[(usize, f32)], index: usize) -> f32 {
    let size = sizes.iter().rev().find(|(at, _)| *at <= index);
    size.or(sizes.first()).map_or(16., |(_, size)| *size)
}

/// A twip is 1/15 of a pixel.
fn pixels(twips: u32) -> Pixels {
    px(twips as f32 / 15.)
}

fn place(
    text: &str,
    format: &ParagraphFormat,
    sizes: &[(usize, f32)],
    runs: &[(usize, f32, TextRun)],
    width: Option<Pixels>,
    window: &Window,
) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut top = px(0.);
    let mut start = 0;
    // Text is not moved out into the margin.
    let hang = pixels(format.indent_left.unwrap_or(0));
    let mut indent = px(format.first_line.unwrap_or(0) as f32 / 15.).max(-hang);
    for hard_line in text.split('\n') {
        let end = start + hard_line.len();
        let mut shaped = Vec::new();
        let within = |(at, _, _): &&(usize, f32, TextRun)| (start..end).contains(at);
        let runs: Vec<_> = runs.iter().filter(within).collect();
        for same_size in runs.chunk_by(|a, b| a.1 == b.1) {
            let &(at, size, _) = same_size[0];
            let runs: Vec<_> = same_size.iter().map(|(_, _, run)| run.clone()).collect();
            let len: usize = runs.iter().map(|run| run.len).sum();
            let part = SharedString::from(text[at..at + len].to_owned());
            let line = window.text_system().shape_line(part, px(size), &runs, None);
            shaped.push((at, size, line));
        }
        let advances = Advances::new(&shaped);
        let mut starts = wrap(hard_line, |i| advances.before(start + i), width, indent);
        starts.push(hard_line.len());
        for cut in starts.windows(2) {
            let range = start + cut[0]..start + cut[1];
            let size = size_at(sizes, start + cut[0]);
            let mut line = line(range, top, &shaped, size, format.line_spacing);
            line.indent = std::mem::take(&mut indent);
            line.wraps = cut[1] < hard_line.len();
            top += line.height;
            lines.push(line);
        }
        start = end + 1;
    }
    lines
}

/// Puts the part of the shaped text that is in `range` on one baseline.
fn line(
    range: Range<usize>,
    top: Pixels,
    shaped: &[(usize, f32, ShapedLine)],
    empty_size: f32,
    spacing: Option<LineSpacing>,
) -> Line {
    let single = match spacing {
        Some(LineSpacing::Multiple(v)) => LINE_HEIGHT * v as f32 / 240.,
        _ => LINE_HEIGHT,
    };
    let mut pieces = Vec::new();
    let mut x = px(0.);
    for (at, size, whole) in shaped {
        let from = range.start.max(*at);
        let to = range.end.min(at + whole.len());
        if from >= to {
            continue;
        }
        let shaped = whole.split_at(to - at).0.split_at(from - at).1;
        let piece = Piece {
            start: from,
            x,
            height: px(size * single),
            shaped,
        };
        x += piece.shaped.width();
        pieces.push(piece);
    }
    let (mut baseline, mut below) = (px(0.), px(0.));
    for piece in &pieces {
        baseline = baseline.max(piece.baseline());
        below = below.max(piece.height - piece.baseline());
    }
    let height = if pieces.is_empty() {
        px(empty_size * single)
    } else {
        baseline + below
    };
    let wanted = match spacing {
        Some(LineSpacing::Exactly(v)) => pixels(v),
        Some(LineSpacing::AtLeast(v)) => height.max(pixels(v)),
        _ => height,
    };
    baseline += (wanted - height) / 2.;
    let height = wanted;
    Line {
        range,
        top,
        baseline,
        height,
        indent: px(0.),
        left: px(0.),
        wraps: false,
        pieces,
    }
}

/// How much width the text before an offset takes, whatever direction it runs in.
struct Advances(Vec<(usize, Pixels)>, Pixels);

impl Advances {
    fn new(shaped: &[(usize, f32, ShapedLine)]) -> Self {
        let mut advances = Vec::new();
        for (at, _, line) in shaped {
            let glyphs: Vec<_> = line.runs.iter().flat_map(|r| r.glyphs.iter()).collect();
            for (i, glyph) in glyphs.iter().enumerate() {
                let end = glyphs.get(i + 1).map_or(line.width(), |g| g.position.x);
                advances.push((at + glyph.index, end - glyph.position.x));
            }
        }
        advances.sort_by_key(|(at, _)| *at);
        let mut total = px(0.);
        for (_, advance) in &mut advances {
            let before = total;
            total += *advance;
            *advance = before;
        }
        Self(advances, total)
    }

    fn before(&self, index: usize) -> Pixels {
        let i = self.0.partition_point(|(at, _)| *at < index);
        self.0.get(i).map_or(self.1, |(_, before)| *before)
    }
}

/// Offsets at which lines start. Spaces at the end of a line may reach past the edge.
fn wrap(
    text: &str,
    before: impl Fn(usize) -> Pixels,
    width: Option<Pixels>,
    indent: Pixels,
) -> Vec<usize> {
    let mut starts = vec![0];
    let Some(width) = width else {
        return starts;
    };
    let room = |start| if start == 0 { width - indent } else { width };
    let mut start = 0;
    let mut fits_to = 0;
    let segmenter = LineSegmenter::new_for_non_complex_scripts(Default::default());
    for end in segmenter.segment_str(text).filter(|i| *i > 0) {
        let ink_end = text[..end].trim_end().len();
        while before(ink_end.max(start)) - before(start) > room(start) {
            start = if fits_to > start {
                fits_to
            } else {
                // A word longer than the line is cut where it stops fitting.
                let mut cuts = text[start..ink_end]
                    .grapheme_indices(true)
                    .map(|(i, _)| start + i)
                    .skip(1)
                    .peekable();
                let Some(first) = cuts.peek().copied() else {
                    break;
                };
                cuts.take_while(|cut| before(*cut) - before(start) <= room(start))
                    .last()
                    .unwrap_or(first)
            };
            starts.push(start);
        }
        fits_to = end;
    }
    starts
}

impl Element for RunText {
    type RequestLayoutState = Vec<(usize, f32, TextRun)>;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let runs = self.runs(&window.text_style());
        let kept = runs.clone();
        let (text, sizes, format) = (self.text.clone(), self.sizes.clone(), self.format);
        let layout = self.layout.clone();
        let id =
            window.request_measured_layout(Style::default(), move |known, available, window, _| {
                let width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let mut placed = layout.0.borrow_mut();
                if placed.wrapped_to != Some(width) {
                    placed.lines = place(&text, &format, &sizes, &runs, width, window);
                    placed.wrapped_to = Some(width);
                }
                let line_width = |l: &Line| l.x(l.range.end) - l.left + l.indent;
                let widest = placed
                    .lines
                    .iter()
                    .map(line_width)
                    .fold(px(0.), Pixels::max);
                let height = placed.lines.last().map_or(px(0.), |l| l.top + l.height);
                size(width.map_or(widest, |w| widest.min(w)).ceil(), height)
            });
        (id, kept)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        runs: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) {
        let mut placed = self.layout.0.borrow_mut();
        placed.bounds = bounds;
        // The last width tried while measuring is not always the one chosen.
        let width = bounds.size.width;
        let fits = |w: Pixels| (w - width).abs() < px(1.);
        if !placed.wrapped_to.flatten().is_some_and(fits) {
            placed.lines = place(
                &self.text,
                &self.format,
                &self.sizes,
                runs,
                Some(width),
                window,
            );
            placed.wrapped_to = Some(Some(width));
        }
        for line in &mut placed.lines {
            // Spaces at the end do not move the text.
            let ink = self.text[line.range.clone()].trim_end();
            let used = line.x(line.range.start + ink.len()) - line.left;
            let room = (width - line.indent - used).max(px(0.));
            let shift = match self.format.align.unwrap_or_default() {
                Align::Left => px(0.),
                Align::Center => room / 2.,
                Align::Right => room,
                Align::Justify => {
                    if line.wraps {
                        line.stretch(ink, room);
                    }
                    px(0.)
                }
            };
            line.left = line.indent + shift;
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        for line in &self.layout.0.borrow().lines {
            for piece in &line.pieces {
                let y = line.top + line.baseline - piece.baseline();
                let at = bounds.origin + point(line.left + piece.x, y);
                let (text, height) = (&piece.shaped, piece.height);
                // A glyph that cannot be drawn must not take the rest of the page with it.
                let _ = text.paint_background(at, height, TextAlign::Left, None, window, cx);
                let _ = text.paint(at, height, TextAlign::Left, None, window, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn aligned_text_is_hit_where_it_is_drawn(cx: &mut gpui::TestAppContext) {
        use gpui::{ParentElement, Styled, div};
        let cx = cx.add_empty_window();
        let mut starts = Vec::new();
        for align in [Align::Left, Align::Center, Align::Right] {
            let format = ParagraphFormat {
                align: Some(align),
                ..ParagraphFormat::default()
            };
            let text = RunText::new("abc de\nf".into(), vec![], vec![(0, 16.)], vec![], format);
            let layout = text.layout().clone();
            let space = size(px(300.), px(200.));
            cx.draw(point(px(10.), px(10.)), space, |_, _| {
                div().w(px(300.)).child(text)
            });
            for index in 0..=8 {
                let caret = layout.caret(index).unwrap();
                assert!(caret.left() >= px(10.) && caret.left() <= px(310.));
                let at = point(caret.left(), caret.center().y);
                assert_eq!(layout.index_at(at), index, "{align:?}");
            }
            starts.push(layout.caret(0).unwrap().left());
        }
        assert!(starts[0] < starts[1] && starts[1] < starts[2]);
        assert_eq!(starts[0], px(10.));
    }

    #[gpui::test]
    fn justified_lines_reach_both_edges(cx: &mut gpui::TestAppContext) {
        use gpui::{ParentElement, Styled, div};
        let cx = cx.add_empty_window();
        let content = "aa bb cc dd ee ff gg hh ii jj";
        let mut draw = |line_spacing| {
            let format = ParagraphFormat {
                align: Some(Align::Justify),
                first_line: Some(300),
                line_spacing,
                ..ParagraphFormat::default()
            };
            // The change of size in the middle of a word must not add space.
            let sizes = vec![(0, 16.), (4, 20.)];
            let text = RunText::new(content.into(), vec![], sizes, vec![], format);
            let layout = text.layout().clone();
            cx.draw(point(px(0.), px(0.)), size(px(130.), px(900.)), |_, _| {
                div().w(px(130.)).child(text)
            });
            layout
        };
        let layout = draw(Some(LineSpacing::Exactly(450)));
        assert_eq!(layout.caret(0).unwrap().left(), px(20.));
        let first = layout.line(0).unwrap();
        assert!(first.end > 4 && first.end < content.len());
        let ink = content[first.clone()].trim_end().len();
        let edge = layout.caret(ink).unwrap().left();
        assert!((edge - px(130.)).abs() < px(0.1), "{edge:?}");
        let second = layout.caret(first.end).unwrap();
        assert_eq!(second.origin, point(px(0.), px(30.)));
        for index in 0..=content.len() {
            let caret = layout.caret(index).unwrap();
            let at = point(caret.left(), caret.center().y);
            assert_eq!(layout.index_at(at), index);
        }
        // The last line keeps its spaces.
        let last = layout.line(content.len()).unwrap();
        assert!(layout.caret(last.end).unwrap().left() < px(129.));

        let mut height = |spacing| draw(spacing).caret(0).unwrap().size.height;
        let single = height(None);
        assert_eq!(height(Some(LineSpacing::Multiple(480))), single * 2.);
        assert_eq!(height(Some(LineSpacing::AtLeast(15))), single);
    }

    #[test]
    fn lines_break_between_words_and_inside_long_ones() {
        // Every byte is 1 px wide.
        let lines = |text: &str, width| wrap(text, |i| px(i as f32), Some(px(width)), px(0.));
        assert_eq!(lines("ab cd ef", 5.), [0, 6]);
        assert_eq!(lines("ab cd ef", 4.), [0, 3, 6]);
        assert_eq!(lines("a bcdefgh i", 3.), [0, 2, 5, 8]);
        assert_eq!(lines("한글", 1.), [0, 3]);
        assert_eq!(lines("", 1.), [0]);
        assert_eq!(wrap("ab cd", |i| px(i as f32), None, px(0.)), [0]);
        // The indent takes room from the first line only.
        let indented = |by| wrap("ab cd ef", |i| px(i as f32), Some(px(5.)), px(by));
        assert_eq!(indented(1.), [0, 3]);
        assert_eq!(indented(9.), [0, 1, 6]);
        assert_eq!(indented(-3.), [0]);
    }
}
