//! Which installed font shows the text when the document names one. The document keeps its name.

use std::ops::Range;

use gpui::{App, AppContext, Global, SharedString, font, px};
use model::CharFormat;

/// Localized names of the same font.
const SAME: [[&str; 2]; 9] = [
    ["맑은 고딕", "Malgun Gothic"],
    ["굴림", "Gulim"],
    ["돋움", "Dotum"],
    ["바탕", "Batang"],
    ["궁서", "Gungsuh"],
    ["함초롬바탕", "HCR Batang"],
    ["함초롬돋움", "HCR Dotum"],
    ["나눔고딕", "NanumGothic"],
    ["나눔명조", "NanumMyeongjo"],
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

/// The font families installed on this computer, sorted.
#[derive(Default)]
pub struct Fonts(pub Vec<SharedString>);

impl Global for Fonts {}

/// Lists the installed fonts in the background, which takes too long for the main thread.
pub fn load(cx: &mut App) {
    let text_system = cx.text_system().clone();
    let names = cx.background_spawn(async move { text_system.all_font_names() });
    cx.spawn(async move |cx| {
        let names = names.await;
        cx.update(|cx| {
            let shown = names.into_iter().filter(|n| !n.starts_with('.'));
            cx.set_global(Fonts(shown.map(SharedString::from).collect()));
            crate::refresh_all(cx);
        });
    })
    .detach();
}

impl Fonts {
    fn installed(&self, name: &str) -> Option<SharedString> {
        let name = name.to_lowercase();
        self.0.iter().find(|n| n.to_lowercase() == name).cloned()
    }

    /// The font of that name, or else one that looks similar.
    pub fn shown(&self, name: &str, east_asian: bool) -> Option<SharedString> {
        let same = SAME
            .iter()
            .filter(|names| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
        self.installed(name)
            .or_else(|| same.flatten().find_map(|n| self.installed(n)))
            .or_else(|| {
                similar(name, east_asian)
                    .iter()
                    .find_map(|n| self.installed(n))
            })
    }

    /// The parts of `text` that are shown in a font of their own.
    pub fn families(
        &self,
        text: &str,
        formats: &[(Range<usize>, CharFormat)],
    ) -> Vec<(Range<usize>, SharedString)> {
        let mut out = Vec::new();
        for (range, format) in formats {
            for (part, east_asian) in scripts(&text[range.clone()]) {
                let name = font_of(format, east_asian);
                if let Some(family) = name.and_then(|n| self.shown(n, east_asian)) {
                    out.push((range.start + part.start..range.start + part.end, family));
                }
            }
        }
        out
    }
}

/// What choosing a font changes. One without Korean letters leaves the font of Korean text alone.
pub fn choice(name: &SharedString, cx: &App) -> CharFormat {
    let text_system = cx.text_system();
    let id = text_system.resolve_font(&font(name.clone()));
    let korean = text_system.advance(id, px(16.), '가').is_ok();
    CharFormat {
        latin_font: Some(name.as_ref().into()),
        east_asian_font: korean.then(|| name.as_ref().into()),
        ..CharFormat::default()
    }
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
        let mark = matches!(c, '\u{300}'..='\u{36F}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}');
        let east_asian = matches!(c,
            '\u{1100}'..='\u{11FF}' | '\u{2E80}'..='\u{A4CF}' | '\u{A960}'..='\u{A97F}'
            | '\u{AC00}'..='\u{D7FF}' | '\u{F900}'..='\u{FAFF}' | '\u{FE30}'..='\u{FE4F}'
            | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFF}');
        match out.last_mut() {
            Some((range, same)) if mark || *same == east_asian => range.end = end,
            _ => out.push((at..end, east_asian)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fonts_are_shown_in_similar_ones() {
        let fonts = |names: &[&'static str]| Fonts(names.iter().map(|n| (*n).into()).collect());
        let mac = fonts(&[
            "Apple SD Gothic Neo",
            "AppleMyungjo",
            "Arial",
            "Helvetica Neue",
            "Menlo",
            "Times New Roman",
        ]);
        let shown = |name, east_asian| mac.shown(name, east_asian).unwrap().to_string();
        assert_eq!(shown("arial", false), "Arial");
        assert_eq!(shown("Calibri", false), "Helvetica Neue");
        assert_eq!(shown("Cambria", false), "Times New Roman");
        assert_eq!(shown("Noto Sans Serif", false), "Helvetica Neue");
        assert_eq!(shown("Consolas", false), "Menlo");
        assert_eq!(shown("맑은 고딕", true), "Apple SD Gothic Neo");
        assert_eq!(shown("함초롬바탕", true), "AppleMyungjo");
        let windows = fonts(&["Batang", "Malgun Gothic"]);
        assert_eq!(windows.shown("바탕", true).unwrap(), "Batang");
        assert_eq!(fonts(&[]).shown("Arial", false), None);

        let format = CharFormat {
            latin_font: Some("Arial".into()),
            east_asian_font: Some("바탕".into()),
            ..CharFormat::default()
        };
        assert_eq!(
            mac.families("xa한b", &[(1..6, format)]),
            [
                (1..2, "Arial".into()),
                (2..5, "AppleMyungjo".into()),
                (5..6, "Arial".into())
            ]
        );
    }
}
