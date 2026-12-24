//! Numbers and bullets in front of paragraphs. They follow from the order of the paragraphs, so
//! they are counted when the document is shown and are never part of its text.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{Align, CharFormat, Document, NodeId, ParagraphFormat, Profile, RunFormat};

/// Levels of a list, as many as Word has.
pub const LEVELS: usize = 9;

/// The place of a paragraph in a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    /// Key in `Styles::lists`.
    pub list: u32,
    pub level: usize,
    /// What the paragraph sets for its label.
    pub format: CharFormat,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct List {
    /// Lists with the same one go on counting together.
    pub counter: u32,
    pub levels: Vec<ListLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListLevel {
    pub start: u32,
    /// Starts anew where the list first shows up, even if another one shares its counter.
    pub starts_anew: bool,
    /// Starts anew after a paragraph of a level below this one, counted from 0.
    pub restart_below: usize,
    pub numbers: NumberStyle,
    /// `%1` to `%9` stand for the numbers of the levels.
    pub text: String,
    /// Shows the numbers of all levels as digits.
    pub only_digits: bool,
    pub format: CharFormat,
    pub layout: ParagraphFormat,
    /// Which end of the label is at the start of the first line.
    pub align: Align,
    pub gap: Gap,
    /// The other lines start below the text of the first one, not below the label.
    pub hangs: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum NumberStyle {
    #[default]
    Decimal,
    /// 01, 02, …
    DecimalZero,
    UpperRoman,
    LowerRoman,
    UpperLetter,
    LowerLetter,
    /// 가, 나, 다, …
    Syllable,
    /// ㄱ, ㄴ, ㄷ, …
    Consonant,
    /// ①, ②, ③, …
    Circled,
    /// ㉮, ㉯, ㉰, …
    CircledSyllable,
    Hidden,
}

/// What is between a label and the text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Gap {
    #[default]
    Tab,
    Space,
    Nothing,
    /// Of the size of the label.
    Percent(u32),
    /// In twips.
    Length(u32),
}

/// What is shown in front of a paragraph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub text: String,
    pub format: CharFormat,
    pub align: Align,
    pub gap: Gap,
    /// The other lines start below the text of the first one, not below the label.
    pub hangs: bool,
}

impl NumberStyle {
    pub fn show(self, n: u32) -> String {
        // Past the last letter Word repeats it: z, aa, bb.
        let letter = |letters: &str| {
            let count = letters.chars().count() as u32;
            let i = n.checked_sub(1)?;
            let letter = letters.chars().nth((i % count) as usize)?;
            // A broken start value must not fill the memory.
            let times = (i / count + 1).min(100) as usize;
            Some(letter.to_string().repeat(times))
        };
        let shown = match self {
            Self::Decimal => None,
            Self::DecimalZero => Some(format!("{n:02}")),
            Self::UpperRoman => roman(n),
            Self::LowerRoman => roman(n).map(|r| r.to_lowercase()),
            Self::UpperLetter => letter("ABCDEFGHIJKLMNOPQRSTUVWXYZ"),
            Self::LowerLetter => letter("abcdefghijklmnopqrstuvwxyz"),
            Self::Syllable => letter("가나다라마바사아자차카타파하"),
            Self::Consonant => letter("ㄱㄴㄷㄹㅁㅂㅅㅇㅈㅊㅋㅌㅍㅎ"),
            Self::Circled => (1..=20)
                .contains(&n)
                .then(|| char::from_u32(0x2460 + n - 1).map(String::from))
                .flatten(),
            Self::CircledSyllable => (1..=14)
                .contains(&n)
                .then(|| char::from_u32(0x326E + n - 1).map(String::from))
                .flatten(),
            Self::Hidden => Some(String::new()),
        };
        shown.unwrap_or_else(|| n.to_string())
    }
}

fn roman(mut n: u32) -> Option<String> {
    const DIGITS: [(u32, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    if !(1..=32767).contains(&n) {
        return None;
    }
    let mut out = String::new();
    for (value, digits) in DIGITS {
        while n >= value {
            out.push_str(digits);
            n -= value;
        }
    }
    Some(out)
}

/// Bullets of fonts with their own character codes, as Unicode characters.
// shortcut: only common bullets are known and others become a dot, add them when a document uses them
pub fn symbols(font: &str, text: &str) -> Option<String> {
    let is_symbol = font.eq_ignore_ascii_case("Symbol");
    if !is_symbol && !font.eq_ignore_ascii_case("Wingdings") {
        return None;
    }
    let shown = |c: char| {
        // The codes are also stored in a private area from U+F000.
        let code = match u32::from(c) {
            code @ 0xF000..=0xF0FF => code - 0xF000,
            code => code,
        };
        match (is_symbol, code) {
            (_, 0x20) => ' ',
            (true, 0x2D) => '−',
            (false, 0x6C) => '●',
            (false, 0x6E) => '■',
            (false, 0x71) => '❑',
            (false, 0x75) => '◆',
            (false, 0x76) => '❖',
            (false, 0xA7) => '▪',
            (false, 0xA8) => '◻',
            (false, 0xD8) => '➢',
            (false, 0xE0) => '→',
            (false, 0xFC) => '✓',
            _ => '•',
        }
    };
    Some(text.chars().map(shown).collect())
}

impl List {
    /// The text of a label on `level` with the numbers counted so far.
    fn text(&self, level: &ListLevel, counts: &[Option<u32>; LEVELS]) -> String {
        let mut out = String::new();
        let mut rest = level.text.as_str();
        while let Some(at) = rest.find('%') {
            out.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            let digit = rest.chars().next().and_then(|c| c.to_digit(10));
            let i = digit.and_then(|d| (d as usize).checked_sub(1));
            let Some((i, shown)) = i.and_then(|i| Some((i, self.levels.get(i)?))) else {
                out.push('%');
                continue;
            };
            rest = &rest[1..];
            let numbers = match level.only_digits {
                true => NumberStyle::Decimal,
                false => shown.numbers,
            };
            out.push_str(&numbers.show(counts.get(i).copied().flatten().unwrap_or(shown.start)));
        }
        out.push_str(rest);
        out
    }
}

impl Document {
    /// The labels of all paragraphs in lists.
    pub fn labels(&self) -> HashMap<NodeId, Label> {
        let styles = &self.styles;
        let mut labels = HashMap::new();
        if styles.list_items.is_empty() {
            return labels;
        }
        let mut counters: BTreeMap<u32, [Option<u32>; LEVELS]> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for p in self.paragraphs() {
            let Some(item) = styles.list_items.get(&p.source.start) else {
                continue;
            };
            let Some(list) = styles.lists.get(&item.list) else {
                continue;
            };
            let counts = counters.entry(list.counter).or_default();
            if seen.insert(item.list) {
                for (count, level) in counts.iter_mut().zip(&list.levels) {
                    if level.starts_anew {
                        *count = None;
                    }
                }
            }
            // Hangul counts levels that were left out, Word only shows their first number.
            if styles.profile == Profile::Hwp {
                let above = counts.iter_mut().zip(&list.levels).take(item.level);
                for (count, level) in above {
                    count.get_or_insert(level.start);
                }
            }
            let (Some(level), Some(count)) =
                (list.levels.get(item.level), counts.get_mut(item.level))
            else {
                continue;
            };
            *count = Some(count.map_or(level.start, |n| n.saturating_add(1)));
            let deeper = counts.iter_mut().zip(&list.levels).skip(item.level + 1);
            for (count, _) in deeper.filter(|(_, l)| item.level < l.restart_below) {
                *count = None;
            }
            let format = styles.resolve(p, &RunFormat::default());
            let label = Label {
                text: list.text(level, counts),
                format: format.with(item.format.clone()).with(level.format.clone()),
                align: level.align,
                gap: level.gap,
                hangs: level.hangs,
            };
            labels.insert(p.id, label);
        }
        labels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_shown_in_their_style() {
        for (style, n, shown) in [
            (NumberStyle::Decimal, 12, "12"),
            (NumberStyle::DecimalZero, 7, "07"),
            (NumberStyle::UpperRoman, 1994, "MCMXCIV"),
            (NumberStyle::LowerRoman, 0, "0"),
            (NumberStyle::LowerLetter, 28, "bb"),
            (NumberStyle::Syllable, 14, "하"),
            (NumberStyle::Syllable, 15, "가가"),
            (NumberStyle::Consonant, 2, "ㄴ"),
            (NumberStyle::Circled, 20, "⑳"),
            (NumberStyle::Circled, 21, "21"),
            (NumberStyle::CircledSyllable, 14, "㉻"),
            (NumberStyle::Hidden, 3, ""),
        ] {
            assert_eq!(style.show(n), shown, "{style:?}");
        }
        assert_eq!(NumberStyle::UpperLetter.show(u32::MAX).len(), 100);
    }
}
