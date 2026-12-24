//! Where the lines of a paragraph are on screen, for the caret, the selection and the mouse.

use std::{ops::Range, sync::Arc};

use gpui::{Bounds, Pixels, Point, point, px, size};
use layout::Line;

/// Layout units in a pixel, of which there are 96 per inch.
const UNITS: f32 = 7200. / 96.;

pub fn pixels(units: i32) -> Pixels {
    px(units as f32 / UNITS)
}

fn units(length: Pixels) -> i32 {
    (f32::from(length) * UNITS).round() as i32
}

/// The lines of one paragraph that are on the pages drawn in this frame, in reading order.
#[derive(Clone, Default)]
pub struct PlacedLines(Vec<(Point<Pixels>, Arc<Line>)>);

impl PlacedLines {
    /// Adds a line whose paragraph area starts at `origin`.
    pub fn push(&mut self, origin: Point<Pixels>, line: Arc<Line>) {
        // Header rows are repeated on every page, but only the first copy is edited.
        let is_repeated = self
            .0
            .last()
            .is_some_and(|(_, last)| line.range.start <= last.range.start);
        if !is_repeated {
            self.0.push((origin, line));
        }
    }

    /// The end of a wrapped line counts as the start of the next one.
    fn line_of(&self, index: usize) -> Option<usize> {
        let i = self.0.iter().rposition(|(_, l)| l.range.start <= index)?;
        // Lines after the ones on screen are not known.
        (index <= self.0[i].1.range.end).then_some(i)
    }

    /// The caret before the character at `index`, as high as its line.
    pub fn caret(&self, index: usize) -> Option<Bounds<Pixels>> {
        let (origin, line) = &self.0[self.line_of(index)?];
        let at = *origin + point(pixels(line.x(index)), px(0.));
        Some(Bounds::new(at, size(px(1.5), pixels(line.height))))
    }

    /// The part of the text on the same line as `index`.
    pub fn line(&self, index: usize) -> Option<Range<usize>> {
        Some(self.0[self.line_of(index)?].1.range.clone())
    }

    /// The character boundary closest to `position`.
    pub fn index_at(&self, position: Point<Pixels>) -> usize {
        let distance = |(origin, line): &&(Point<Pixels>, Arc<Line>)| {
            let bottom = origin.y + pixels(line.height);
            units((origin.y - position.y).max(position.y - bottom)).max(0)
        };
        let closest = self.0.iter().min_by_key(distance);
        closest.map_or(0, |(origin, line)| {
            line.index_at(units(position.x - origin.x))
        })
    }

    /// The offset under `x` one line above or below `index`, which may be on another page.
    pub fn beside(&self, index: usize, down: bool, x: Pixels) -> Option<usize> {
        let i = self.line_of(index)?;
        let i = if down { i + 1 } else { i.checked_sub(1)? };
        let (origin, line) = self.0.get(i)?;
        Some(line.index_at(units(x - origin.x)))
    }

    /// The offset under `x` on the first or last line.
    pub fn edge(&self, last: bool, x: Pixels) -> Option<usize> {
        let line = if last { self.0.last() } else { self.0.first() };
        line.map(|(origin, line)| line.index_at(units(x - origin.x)))
    }
}

/// The part of a line that `range` covers.
pub fn part(origin: Point<Pixels>, line: &Line, range: &Range<usize>) -> Option<Bounds<Pixels>> {
    let start = range.start.max(line.range.start);
    let end = range.end.min(line.range.end);
    (start < end).then(|| {
        let (left, right) = (pixels(line.x(start)), pixels(line.x(end)));
        // A line break has no width of its own.
        let area = size((right - left).max(px(4.)), pixels(line.height));
        Bounds::new(origin + point(left, px(0.)), area)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use layout::fonts::Fonts;
    use model::{Inline, NodeId, Paragraph, ParagraphFormat, RunFormat, Styles};

    #[test]
    fn positions_are_found_across_pages() {
        let text = "ab cd\n가나\n\nef";
        let paragraph = Paragraph {
            id: NodeId(1),
            style: None,
            inlines: vec![Inline::Text {
                text: text.into(),
                format: RunFormat::default(),
            }],
            source: 0..0,
            parent: 0,
            ends_section: false,
            format: ParagraphFormat::default(),
        };
        let mut fonts = Fonts::system();
        let lines = layout::paragraph(
            &paragraph,
            &Styles::default(),
            40_000,
            false,
            layout::Numbers::default(),
            &[],
            &mut fonts,
        );
        let lines: Vec<_> = lines.into_iter().map(Arc::new).collect();
        assert_eq!(lines.len(), 4);
        let mut placed = PlacedLines::default();
        // The last two lines are on the next page.
        let origins = [10., 40., 900., 930.].map(|y| point(px(20.), px(y)));
        for (origin, line) in origins.iter().zip(&lines) {
            placed.push(*origin, line.clone());
        }
        placed.push(point(px(20.), px(2000.)), lines[0].clone());

        for (index, _) in text.char_indices().chain([(text.len(), ' ')]) {
            let caret = placed.caret(index).unwrap();
            assert!(caret.top() < px(1000.));
            assert_eq!(
                placed.index_at(point(caret.left(), caret.center().y)),
                index
            );
        }
        let left = px(20.);
        assert_eq!(placed.beside(0, true, left), Some(6));
        assert_eq!(placed.beside(6, true, left), Some(13));
        assert_eq!(placed.beside(13, false, left), Some(6));
        assert_eq!(placed.beside(0, false, left), None);
        assert_eq!(placed.beside(text.len(), true, left), None);
        let parts = |range| {
            let lines = lines.iter();
            lines.filter_map(|l| part(origins[0], l, &range)).count()
        };
        assert_eq!(parts(1..text.len()), 4);
        assert_eq!(parts(1..2), 1);
        assert_eq!(parts(3..3), 0);

        // Lines that are not on screen have no position.
        let mut first = PlacedLines::default();
        first.push(origins[0], lines[0].clone());
        assert!(first.caret(7).is_none());
    }
}
