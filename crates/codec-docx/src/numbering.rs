//! Lists from `numbering.xml`, for display.

use std::{collections::BTreeMap, sync::Arc};

use codec_opc::xml::{self, Element};
use model::{Align, CharFormat, Gap, LEVELS, List, ListLevel, NumberStyle, ParagraphFormat};

use crate::{
    DocxError, split,
    styles::{Theme, char_format, is_on, paragraph_format},
};

#[derive(Default)]
pub struct Numbering {
    /// By `numId`.
    pub lists: BTreeMap<u32, List>,
    /// Levels that belong to a paragraph style, by `numId` and style.
    links: BTreeMap<(u32, String), usize>,
}

/// What `numPr` sets. The list 0 is none at all.
#[derive(Clone, Copy, Default)]
pub struct ListPlace {
    pub list: Option<u32>,
    pub level: Option<usize>,
}

impl ListPlace {
    pub fn read(xml: &str, w: &str, properties: &Element) -> Result<Self, DocxError> {
        let Some(e) = properties.child(&format!("{w}numPr")) else {
            return Ok(Self::default());
        };
        Ok(Self {
            list: number(xml, w, e, "numId")?,
            level: number(xml, w, e, "ilvl")?.map(|v| v as usize),
        })
    }

    pub fn is_set(self) -> bool {
        self.list.is_some() || self.level.is_some()
    }

    pub fn with(self, over: Self) -> Self {
        Self {
            list: over.list.or(self.list),
            // Another list does not go on with the level of the one before.
            level: over.level.or(self.level.filter(|_| over.list.is_none())),
        }
    }
}

impl Numbering {
    /// The place for paragraphs of `style`, which sets `place`.
    pub fn of_style(&self, style: &str, place: ListPlace) -> ListPlace {
        let link = place.list.map(|list| (list, style.to_owned()));
        let link = link.and_then(|key| self.links.get(&key).copied());
        ListPlace {
            level: link.or(place.level),
            ..place
        }
    }

    /// The number of the list and its level at `place`.
    pub fn level(&self, place: ListPlace) -> Option<(u32, &ListLevel)> {
        let id = place.list?;
        let level = self.lists.get(&id)?.levels.get(place.level.unwrap_or(0))?;
        Some((id, level))
    }

    pub fn read(xml: &str, theme: &Theme) -> Result<Self, DocxError> {
        let root = xml::parse(xml)?;
        let w = split(root.name).0;
        let name = |local: &str| format!("{w}{local}");
        let children = |local: &str| {
            let name = name(local);
            root.children.iter().filter(move |e| e.name == name)
        };
        let mut shared: BTreeMap<u32, &Element> = BTreeMap::new();
        let mut by_style: BTreeMap<String, &Element> = BTreeMap::new();
        for e in children("abstractNum") {
            if let Some(id) = parsed(e.attr(xml, &name("abstractNumId"))?) {
                shared.insert(id, e);
            }
            if let Some(style) = text(xml, w, e, "styleLink")? {
                by_style.insert(style, e);
            }
        }
        let mut out = Self::default();
        for num in children("num") {
            let id = parsed(num.attr(xml, &name("numId"))?);
            let counter = number(xml, w, num, "abstractNumId")?;
            let (Some(id), Some(counter)) = (id, counter) else {
                continue;
            };
            let Some(mut source) = shared.get(&counter).copied() else {
                continue;
            };
            // The levels may be with a list style instead.
            if let Some(style) = text(xml, w, source, "numStyleLink")? {
                source = by_style.get(&style).copied().unwrap_or(source);
            }
            let mut levels: Vec<ListLevel> = (0..LEVELS).map(empty).collect();
            let overrides = num
                .children
                .iter()
                .filter(|e| e.name == name("lvlOverride"));
            for e in source.children.iter().chain(overrides) {
                let is_override = e.name == name("lvlOverride");
                let level = match is_override {
                    true => e.child(&name("lvl")),
                    false => Some(e).filter(|e| e.name == name("lvl")),
                };
                let Some(i) = parsed(e.attr(xml, &name("ilvl"))?).map(|i| i as usize) else {
                    continue;
                };
                let Some(place) = levels.get_mut(i) else {
                    continue;
                };
                if let Some(level) = level {
                    *place = read_level(xml, w, level, i, theme)?;
                    if let Some(style) = text(xml, w, level, "pStyle")? {
                        out.links.insert((id, style), i);
                    }
                }
                if is_override && let Some(start) = number(xml, w, e, "startOverride")? {
                    place.start = start;
                    place.starts_anew = true;
                }
            }
            out.lists.insert(id, List { counter, levels });
        }
        Ok(out)
    }
}

fn empty(level: usize) -> ListLevel {
    ListLevel {
        start: 0,
        starts_anew: false,
        restart_below: level,
        numbers: NumberStyle::Decimal,
        text: String::new(),
        only_digits: false,
        format: CharFormat::default(),
        layout: ParagraphFormat::default(),
        align: Align::Left,
        gap: Gap::Tab,
    }
}

fn read_level(
    xml: &str,
    w: &str,
    e: &Element,
    index: usize,
    theme: &Theme,
) -> Result<ListLevel, DocxError> {
    let mut level = empty(index);
    level.start = number(xml, w, e, "start")?.unwrap_or(0);
    if let Some(below) = number(xml, w, e, "lvlRestart")? {
        level.restart_below = index.min(below as usize);
    }
    // shortcut: other styles such as `ordinal` or `koreanCounting` show digits, add them when a document uses them
    let numbers = text(xml, w, e, "numFmt")?;
    level.numbers = match numbers.as_deref() {
        Some("decimalZero") => NumberStyle::DecimalZero,
        Some("upperRoman") => NumberStyle::UpperRoman,
        Some("lowerRoman") => NumberStyle::LowerRoman,
        Some("upperLetter") => NumberStyle::UpperLetter,
        Some("lowerLetter") => NumberStyle::LowerLetter,
        Some("ganada") => NumberStyle::Syllable,
        Some("chosung") => NumberStyle::Consonant,
        Some("decimalEnclosedCircle") => NumberStyle::Circled,
        Some("none") => NumberStyle::Hidden,
        _ => NumberStyle::Decimal,
    };
    level.text = text(xml, w, e, "lvlText")?.unwrap_or_default();
    level.only_digits = match e.child(&format!("{w}isLgl")) {
        Some(e) => is_on(e.attr(xml, &format!("{w}val"))?.as_deref().unwrap_or("1")),
        None => false,
    };
    level.align = match text(xml, w, e, "lvlJc")?.as_deref() {
        Some("center") => Align::Center,
        Some("right" | "end") => Align::Right,
        _ => Align::Left,
    };
    level.gap = match text(xml, w, e, "suff")?.as_deref() {
        Some("space") => Gap::Space,
        Some("nothing") => Gap::Nothing,
        _ => Gap::Tab,
    };
    if let Some(properties) = e.child(&format!("{w}pPr")) {
        level.layout = paragraph_format(xml, w, properties)?;
    }
    if let Some(properties) = e.child(&format!("{w}rPr")) {
        level.format = char_format(xml, w, properties, theme)?;
    }
    let font = level.format.latin_font.as_deref();
    let font = font.filter(|_| numbers.as_deref() == Some("bullet"));
    if let Some(shown) = font.and_then(|font| symbols(font, &level.text)) {
        level.text = shown;
        // Many fonts have these characters, but none is sure to be on this computer.
        let font: Arc<str> = "Arial".into();
        level.format.latin_font = Some(font.clone());
        level.format.east_asian_font = Some(font);
    }
    Ok(level)
}

/// Bullets of fonts with their own character codes, as Unicode characters.
// shortcut: only common bullets are known and others become a dot, add them when a document uses them
fn symbols(font: &str, text: &str) -> Option<String> {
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

fn text(xml: &str, w: &str, e: &Element, name: &str) -> Result<Option<String>, DocxError> {
    match e.child(&format!("{w}{name}")) {
        Some(e) => Ok(e.attr(xml, &format!("{w}val"))?),
        None => Ok(None),
    }
}

fn number(xml: &str, w: &str, e: &Element, name: &str) -> Result<Option<u32>, DocxError> {
    Ok(parsed(text(xml, w, e, name)?))
}

fn parsed(value: Option<String>) -> Option<u32> {
    value.and_then(|v| v.parse().ok())
}
