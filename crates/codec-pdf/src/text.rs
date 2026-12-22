//! The text layer of a page: where each character is, for selecting, copying and searching.

use std::ops::Range;

/// Points from the top left corner of the page as shown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Area {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Area {
    fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    fn join(&self, other: &Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// Whether a character goes on in this line. Characters of turned text are wider than high.
    fn goes_on(&self, next: &Self) -> bool {
        let follows = |a: Range<f32>, b: Range<f32>, gap: f32| {
            let common = a.end.min(b.end) - a.start.max(b.start);
            let size = (a.end - a.start).min(b.end - b.start);
            common > size / 2. && gap < size * 2.
        };
        if next.right - next.left > next.bottom - next.top {
            let gap = (next.top - self.bottom).max(self.top - next.bottom);
            follows(self.left..self.right, next.left..next.right, gap)
        } else {
            let gap = (next.left - self.right).max(self.left - next.right);
            follows(self.top..self.bottom, next.top..next.bottom, gap)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Character {
    pub value: char,
    /// Empty for line breaks.
    pub area: Area,
    /// Where it starts on the baseline, in points from the top left corner of the page.
    pub origin: (f32, f32),
}

#[derive(Clone, Debug, Default)]
pub struct Text {
    pub characters: Vec<Character>,
}

impl Text {
    /// The gap between characters that is closest to a point.
    // shortcut: assumes text that runs from left to right, use the direction of the line when turned or Arabic text has to be selected precisely
    pub fn at(&self, x: f32, y: f32) -> Option<usize> {
        let outside = |at: f32, from: f32, to: f32| (from - at).max(at - to).max(0.);
        let placed = self.characters.iter().enumerate();
        let (i, c) = placed.filter(|(_, c)| !c.area.is_empty()).min_by(|a, b| {
            let distance = |a: &Area| (outside(y, a.top, a.bottom), outside(x, a.left, a.right));
            let (a, b) = (distance(&a.1.area), distance(&b.1.area));
            a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
        })?;
        Some(i + usize::from(x > (c.area.left + c.area.right) / 2.))
    }

    fn part(&self, range: &Range<usize>) -> &[Character] {
        let end = range.end.min(self.characters.len());
        &self.characters[range.start.min(end)..end]
    }

    /// One area for each line of the range.
    pub fn areas(&self, range: &Range<usize>) -> Vec<Area> {
        let mut areas: Vec<Area> = Vec::new();
        for c in self.part(range).iter().filter(|c| !c.area.is_empty()) {
            match areas.last_mut() {
                Some(last) if last.goes_on(&c.area) => *last = last.join(&c.area),
                _ => areas.push(c.area),
            }
        }
        areas
    }

    /// The text of the range with plain line breaks.
    pub fn copy(&self, range: &Range<usize>) -> String {
        let text: String = self.part(range).iter().map(|c| c.value).collect();
        text.replace("\r\n", "\n").replace('\r', "\n")
    }

    /// Every place of `query`, in any case. Spaces also match line breaks.
    pub fn find(&self, query: &str) -> Vec<Range<usize>> {
        let plain = |c: char| if c.is_whitespace() { ' ' } else { c };
        let query: Vec<char> = query
            .trim()
            .chars()
            .map(plain)
            .flat_map(char::to_lowercase)
            .collect();
        if query.is_empty() {
            return Vec::new();
        }
        // A character may have several in lower case, and a line break is two characters.
        let mut text: Vec<(char, usize)> = Vec::new();
        for (i, c) in self.characters.iter().enumerate() {
            for lower in plain(c.value).to_lowercase() {
                if lower != ' ' || text.last().is_none_or(|(before, _)| *before != ' ') {
                    text.push((lower, i));
                }
            }
        }
        let mut found = Vec::new();
        let mut at = 0;
        while let Some(part) = text.get(at..at + query.len()) {
            if part.iter().map(|(c, _)| c).eq(&query) {
                found.push(part[0].1..part[query.len() - 1].1 + 1);
                at += query.len();
            } else {
                at += 1;
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searching_ignores_case_and_line_breaks() {
        let characters = "하나 둘\r\n셋 HAHAHA".chars().map(|value| Character {
            value,
            area: Area::default(),
            origin: (0., 0.),
        });
        let text = Text {
            characters: characters.collect(),
        };
        let found: Vec<_> = text.find("둘 셋").iter().map(|r| text.copy(r)).collect();
        assert_eq!(found, ["둘\n셋"]);
        assert_eq!(text.find("haha").len(), 1);
        assert_eq!(text.find("ha").len(), 3);
        assert!(text.find(" ").is_empty());
        assert!(text.find("넷").is_empty());
    }
}
