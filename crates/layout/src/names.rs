//! Which font stands in for one the document names. The document keeps its name.

use std::ops::Range;

use model::CharFormat;

/// Localized names of the same font, and fonts made with the same widths.
const SAME: [[&str; 2]; 14] = [
    ["맑은 고딕", "Malgun Gothic"],
    ["굴림", "Gulim"],
    ["돋움", "Dotum"],
    ["바탕", "Batang"],
    ["궁서", "Gungsuh"],
    ["함초롬바탕", "HCR Batang"],
    ["함초롬돋움", "HCR Dotum"],
    ["나눔고딕", "NanumGothic"],
    ["나눔명조", "NanumMyeongjo"],
    ["Arial", "Liberation Sans"],
    ["Times New Roman", "Liberation Serif"],
    ["Courier New", "Liberation Mono"],
    ["Calibri", "Carlito"],
    ["Cambria", "Caladea"],
];

/// Fonts that come with macOS, Windows or Linux, in the order to try them.
const KOREAN_SANS: &[&str] = &[
    "Apple SD Gothic Neo",
    "Malgun Gothic",
    "Noto Sans CJK KR",
    "NanumGothic",
];
const KOREAN_SERIF: &[&str] = &[
    "AppleMyungjo",
    "Batang",
    "Noto Serif CJK KR",
    "NanumMyeongjo",
];
const SANS: &[&str] = &[
    "Helvetica Neue",
    "Arial",
    "Calibri",
    "Carlito",
    "Liberation Sans",
];
const SERIF: &[&str] = &["Times New Roman", "Cambria", "Caladea", "Liberation Serif"];
const MONO: &[&str] = &["Menlo", "Consolas", "DejaVu Sans Mono", "Liberation Mono"];

/// Tried for characters the wanted font does not have, with whether they are for Korean text.
pub const FALLBACK: [(&str, bool); 5] = [
    ("Malgun Gothic", true),
    ("Arial", false),
    ("Arial Unicode MS", false),
    ("Segoe UI Symbol", false),
    ("Noto Sans Symbols2", false),
];

/// Names to look for, the best first: the font itself, its equals, and similar fonts.
pub fn candidates(name: &str, east_asian: bool) -> impl Iterator<Item = &str> {
    let same = SAME
        .iter()
        .filter(move |names| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
    [name]
        .into_iter()
        .chain(same.flatten().copied())
        .chain(similar(name, east_asian).iter().copied())
}

/// Whether the character is drawn onto the one before it.
pub fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36F}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}')
}

/// The font the document names for Latin or for Korean, Chinese and Japanese text.
pub fn font_of(format: &CharFormat, east_asian: bool) -> Option<&str> {
    if east_asian {
        format.east_asian_font.as_deref()
    } else {
        format.latin_font.as_deref()
    }
}

fn similar(name: &str, east_asian: bool) -> &'static [&'static str] {
    let name = name.to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
    let serif = [
        "바탕", "명조", "궁서", "batang", "myeongjo", "myungjo", "gungsuh",
    ];
    match east_asian {
        true if has(&serif) || has(&["serif"]) => KOREAN_SERIF,
        true => KOREAN_SANS,
        false if has(&["mono", "consolas", "courier", "menlo"]) => MONO,
        false if has(&["sans"]) => SANS,
        false if has(&serif) || has(&["serif", "times", "cambria", "georgia", "garamond"]) => SERIF,
        false => SANS,
    }
}

/// Cuts the text between Latin and Korean, Chinese and Japanese characters.
pub fn scripts(text: &str) -> Vec<(Range<usize>, bool)> {
    let mut out: Vec<(Range<usize>, bool)> = Vec::new();
    for (at, c) in text.char_indices() {
        let end = at + c.len_utf8();
        // Combining marks stay with the character before them.
        let east_asian = matches!(c,
            '\u{1100}'..='\u{11FF}' | '\u{2E80}'..='\u{A4CF}' | '\u{A960}'..='\u{A97F}'
            | '\u{AC00}'..='\u{D7FF}' | '\u{F900}'..='\u{FAFF}' | '\u{FE30}'..='\u{FE4F}'
            | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFF}');
        match out.last_mut() {
            Some((range, same)) if is_mark(c) || *same == east_asian => range.end = end,
            _ => out.push((at..end, east_asian)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fonts_have_localized_and_similar_names() {
        let has = |name, east_asian, other| candidates(name, east_asian).any(|n| n == other);
        assert_eq!(candidates("바탕", true).next(), Some("바탕"));
        assert!(has("바탕", true, "Batang") && has("바탕", true, "AppleMyungjo"));
        assert!(!has("Arial", false, "AppleMyungjo"));
        // Lines break at the same places with a font of the same widths.
        let mut names = candidates("Courier New", false).filter(|n| *n != "Courier New");
        assert_eq!(names.next(), Some("Liberation Mono"));
    }
}
