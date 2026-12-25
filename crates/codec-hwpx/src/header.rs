//! Formats in `header.xml`. Text and paragraphs refer to complete formats by id, so a changed
//! format is a new entry next to the one it was made from.

use std::{collections::BTreeMap, ops::Range, sync::Arc};

use codec_opc::xml::{self, Element};
use model::{
    Align, Border, CellBorders, CharFormat, Gap, LEVELS, LineSpacing, List, ListLevel, NumberStyle,
    ParagraphFormat, Script, TabAlign, TabStop, symbols,
};
use quick_xml::escape::escape;

use crate::{HwpxError, split};

/// HWP units (1/100 pt) in a twip.
const TWIP: i32 = 5;

pub struct Header {
    xml: String,
    pub chars: BTreeMap<String, CharFormat>,
    pub paragraphs: BTreeMap<String, ParagraphFormat>,
    /// The list and level of paragraph formats that have one.
    pub headings: BTreeMap<String, Heading>,
    /// By the kind and id that headings use.
    pub list_ids: BTreeMap<(String, String), u32>,
    pub lists: BTreeMap<u32, List>,
    /// Character format of each style.
    pub styles: BTreeMap<String, String>,
    /// The style that Hangul gives page numbers.
    pub page_number: Option<String>,
    /// Lines and background of table cells.
    pub fills: BTreeMap<String, (CellBorders, Option<u32>)>,
}

pub struct Heading {
    /// `NUMBER`, `BULLET` or `OUTLINE`, whose list is set by the section.
    pub kind: String,
    pub list: String,
    pub level: usize,
}

pub fn local<'a>(e: &Element<'a>) -> &'a str {
    split(e.name).1
}

fn find<'e, 'x>(e: &'e Element<'x>, name: &str) -> Option<&'e Element<'x>> {
    let mut children = e.children.iter();
    children.find_map(|c| {
        if local(c) == name {
            Some(c)
        } else {
            find(c, name)
        }
    })
}

fn child<'e, 'x>(e: &'e Element<'x>, name: &str) -> Option<&'e Element<'x>> {
    e.children.iter().find(|c| local(c) == name)
}

/// Entries of the list `name` with their ids.
fn entries<'e, 'x>(
    xml: &str,
    root: &'e Element<'x>,
    name: &str,
) -> Result<Vec<(String, &'e Element<'x>)>, HwpxError> {
    let list = find(root, name).map_or(&[][..], |l| &l.children);
    let ids = list.iter().map(|e| Ok((e.attr(xml, "id")?, e)));
    let ids = ids.collect::<Result<Vec<_>, HwpxError>>()?;
    Ok(ids
        .into_iter()
        .filter_map(|(id, e)| Some((id?, e)))
        .collect())
}

impl Header {
    pub fn read(xml: String) -> Result<Self, HwpxError> {
        let root = xml::parse(&xml)?;
        let mut fonts = BTreeMap::new();
        for face in find(&root, "fontfaces").map_or(&[][..], |f| &f.children) {
            let lang = face.attr(&xml, "lang")?.unwrap_or_default();
            for font in &face.children {
                if let (Some(id), Some(name)) = (font.attr(&xml, "id")?, font.attr(&xml, "face")?) {
                    fonts.insert((lang.clone(), id), Arc::<str>::from(name));
                }
            }
        }
        let mut chars = BTreeMap::new();
        for (id, e) in entries(&xml, &root, "charProperties")? {
            chars.insert(id, char_format(&xml, e, &fonts)?);
        }
        let mut tabs = BTreeMap::new();
        for (id, e) in entries(&xml, &root, "tabProperties")? {
            tabs.insert(id, tab_stops(&xml, e)?);
        }
        let mut paragraphs = BTreeMap::new();
        let mut headings = BTreeMap::new();
        for (id, e) in entries(&xml, &root, "paraProperties")? {
            if let Some(heading) = child(e, "heading") {
                let kind = heading.attr(&xml, "type")?.unwrap_or_default();
                let level = heading.attr(&xml, "level")?.and_then(|v| v.parse().ok());
                if kind != "NONE" {
                    let heading = Heading {
                        kind,
                        list: heading.attr(&xml, "idRef")?.unwrap_or_default(),
                        level: level.unwrap_or(0),
                    };
                    headings.insert(id.clone(), heading);
                }
            }
            let mut format = paragraph_format(&xml, e)?;
            let stops = e.attr(&xml, "tabPrIDRef")?.and_then(|id| tabs.get(&id));
            format.tabs = stops.cloned().unwrap_or_default();
            paragraphs.insert(id, format);
        }
        let mut list_ids = BTreeMap::new();
        let mut lists = BTreeMap::new();
        for (name, kinds) in [
            ("numberings", &["NUMBER", "OUTLINE"][..]),
            ("bullets", &["BULLET"]),
        ] {
            for (id, e) in entries(&xml, &root, name)? {
                let levels = levels(&xml, e, &chars)?;
                // Numbers and the outline are counted apart, even with the same look.
                for kind in kinds {
                    let counter = lists.len() as u32;
                    list_ids.insert(((*kind).to_owned(), id.clone()), counter);
                    let levels = levels.clone();
                    lists.insert(counter, List { counter, levels });
                }
            }
        }
        let mut styles = BTreeMap::new();
        let mut page_number = None;
        for (id, e) in entries(&xml, &root, "styles")? {
            if e.attr(&xml, "engName")?.as_deref() == Some("Page Number") {
                page_number = Some(id.clone());
            }
            if let Some(char) = e.attr(&xml, "charPrIDRef")? {
                styles.insert(id, char);
            }
        }
        let mut fills = BTreeMap::new();
        for (id, e) in entries(&xml, &root, "borderFills")? {
            fills.insert(id, border_fill(&xml, e)?);
        }
        Ok(Self {
            chars,
            paragraphs,
            headings,
            list_ids,
            lists,
            styles,
            page_number,
            fills,
            xml,
        })
    }
}

/// Levels of a `numbering` or `bullet`.
// shortcut: labels are placed to the left whatever their `align`, and pictures as bullets are left out, add them when a document uses them
fn levels(
    xml: &str,
    e: &Element,
    chars: &BTreeMap<String, CharFormat>,
) -> Result<Vec<ListLevel>, HwpxError> {
    let bullet = e.attr(xml, "char")?;
    let heads = e.children.iter().filter(|c| local(c) == "paraHead");
    let mut levels = Vec::new();
    // shortcut: the tenth level of Hangul shows no number, add it when a document uses it
    for (i, head) in heads.take(LEVELS).enumerate() {
        let value = |name: &str| -> Result<Option<u32>, HwpxError> {
            Ok(head.attr(xml, name)?.and_then(|v| v.parse().ok()))
        };
        let text = match &bullet {
            Some(bullet) => bullet
                .chars()
                .map(|c| match c {
                    '\u{F000}'..='\u{F0FF}' => {
                        symbols("Wingdings", &c.to_string()).unwrap_or_default()
                    }
                    _ => c.to_string(),
                })
                .collect(),
            None => {
                let path: Vec<_> = (1..=i + 1).map(|n| format!("%{n}")).collect();
                let path = path.join(".");
                head.text(xml)?
                    .replace("^n", &path)
                    .replace("^N", &format!("{path}."))
                    .replace('^', "%")
            }
        };
        let offset = value("textOffset")?.unwrap_or(0);
        let gap = match head.attr(xml, "textOffsetType")?.as_deref() {
            _ if text.is_empty() => Gap::Nothing,
            Some("HWPUNIT") => Gap::Length(offset / TWIP as u32),
            _ => Gap::Percent(offset),
        };
        let numbers = number_style(head.attr(xml, "numFormat")?.as_deref());
        let format = head.attr(xml, "charPrIDRef")?;
        levels.push(ListLevel {
            start: value("start")?.unwrap_or(1),
            starts_anew: false,
            restart_below: i,
            numbers,
            hangs: !text.is_empty() && head.attr(xml, "autoIndent")?.as_deref() == Some("1"),
            text,
            only_digits: false,
            format: format
                .and_then(|id| chars.get(&id).cloned())
                .unwrap_or_default(),
            layout: ParagraphFormat::default(),
            align: Align::Left,
            gap,
        });
    }
    Ok(levels)
}

// shortcut: other styles such as `CIRCLED_LATIN_SMALL` or `IDEOGRAPH` show digits, add them when a document uses them
pub fn number_style(name: Option<&str>) -> NumberStyle {
    match name {
        Some("CIRCLED_DIGIT") => NumberStyle::Circled,
        Some("ROMAN_CAPITAL") => NumberStyle::UpperRoman,
        Some("ROMAN_SMALL") => NumberStyle::LowerRoman,
        Some("LATIN_CAPITAL") => NumberStyle::UpperLetter,
        Some("LATIN_SMALL") => NumberStyle::LowerLetter,
        Some("HANGUL_SYLLABLE") => NumberStyle::Syllable,
        Some("CIRCLED_HANGUL_SYLLABLE") => NumberStyle::CircledSyllable,
        Some("HANGUL_JAMO") => NumberStyle::Consonant,
        _ => NumberStyle::Decimal,
    }
}

pub fn color(value: &str) -> Option<u32> {
    let color = u32::from_str_radix(value.strip_prefix('#')?, 16).ok()?;
    (color <= 0xFF_FFFF).then_some(color)
}

// shortcut: double and dashed lines are drawn solid, diagonals, patterns and gradients are left out, draw them when a document needs it
fn border_fill(xml: &str, e: &Element) -> Result<(CellBorders, Option<u32>), HwpxError> {
    let side = |name: &str| -> Result<Option<Border>, HwpxError> {
        let Some(line) = child(e, name) else {
            return Ok(None);
        };
        if matches!(line.attr(xml, "type")?.as_deref(), None | Some("NONE")) {
            return Ok(None);
        }
        let width = line.attr(xml, "width")?.unwrap_or_default();
        let width = width.trim_end_matches("mm").trim().parse::<f32>();
        // The widest line Hangul offers is 5 mm.
        let width = width.unwrap_or(0.1).clamp(0.1, 5.) * 7200. / 25.4;
        Ok(Some(Border {
            width: width.round() as u32,
            color: line
                .attr(xml, "color")?
                .and_then(|c| color(&c))
                .unwrap_or(0),
        }))
    };
    let borders = CellBorders {
        top: side("topBorder")?,
        right: side("rightBorder")?,
        bottom: side("bottomBorder")?,
        left: side("leftBorder")?,
    };
    let fill = find(e, "winBrush").map(|b| b.attr(xml, "faceColor"));
    let fill = fill.transpose()?.flatten();
    Ok((borders, fill.and_then(|c| color(&c))))
}

// shortcut: the width of Korean text goes for all scripts, tell them apart when a document does
// shortcut: letter spacing is not read, lines saved by Hangul do not show its rule without the original fonts, add it when they can be compared
fn char_format(
    xml: &str,
    e: &Element,
    fonts: &BTreeMap<(String, String), Arc<str>>,
) -> Result<CharFormat, HwpxError> {
    let value = |name: &str, attr: &str| -> Result<Option<String>, HwpxError> {
        Ok(child(e, name)
            .map(|c| c.attr(xml, attr))
            .transpose()?
            .flatten())
    };
    let font = |attr: &str, lang: &str| -> Result<Option<Arc<str>>, HwpxError> {
        let id = value("fontRef", attr)?;
        Ok(id.and_then(|id| fonts.get(&(lang.to_owned(), id)).cloned()))
    };
    let stretch = value("ratio", "hangul")?.and_then(|v| v.parse().ok());
    let color = e.attr(xml, "textColor")?.and_then(|c| color(&c));
    let height = e.attr(xml, "height")?.and_then(|h| h.parse::<u32>().ok());
    let strike = value("strikeout", "shape")?;
    let script = if child(e, "supscript").is_some() {
        Script::Super
    } else if child(e, "subscript").is_some() {
        Script::Sub
    } else {
        Script::Normal
    };
    Ok(CharFormat {
        bold: Some(child(e, "bold").is_some()),
        italic: Some(child(e, "italic").is_some()),
        underline: Some(value("underline", "type")?.as_deref() == Some("BOTTOM")),
        // Hangul writes `3D` for text without a line through it.
        strike: Some(strike.is_some_and(|s| s != "NONE" && s != "3D")),
        color,
        // At most the 4096 pt Hangul allows.
        half_points: height.map(|h| (h / 50).clamp(1, 8192)),
        latin_font: font("latin", "LATIN")?,
        east_asian_font: font("hangul", "HANGUL")?,
        stretch,
        letter_spacing: None,
        // Measured in one picture by Hangul, as the lines it saved do not settle the width.
        half_spaces: Some(e.attr(xml, "useFontSpace")?.as_deref() != Some("1")),
        script: Some(script),
    })
}

/// Elements called `name` of a paragraph format. Those that are not for readers that know
/// `HwpUnitChar` have lengths twice as long as they are.
fn variants<'e, 'x>(e: &'e Element<'x>, name: &str) -> Vec<(&'e Element<'x>, i32)> {
    let mut found = Vec::new();
    for c in &e.children {
        if local(c) == name {
            found.push((c, 2));
        } else if local(c) == "switch" {
            for case in &c.children {
                let scale = if local(case) == "case" { 1 } else { 2 };
                let inner = case.children.iter().filter(|c| local(c) == name);
                found.extend(inner.map(|c| (c, scale)));
            }
        }
    }
    found.sort_by_key(|(_, scale)| *scale);
    found
}

fn number(xml: &str, e: &Element) -> Result<Option<i32>, HwpxError> {
    let value = e.attr(xml, "value")?;
    Ok(value.and_then(|v| v.parse::<f64>().ok()).map(|v| v as i32))
}

// shortcut: automatic stops at the edges (`autoTabLeft`, `autoTabRight`) are not read, add them when a document shows what they do
fn tab_stops(xml: &str, e: &Element) -> Result<Vec<TabStop>, HwpxError> {
    let mut stops: Vec<TabStop> = Vec::new();
    for (item, scale) in variants(e, "tabItem") {
        let at = item.attr(xml, "pos")?.and_then(|v| v.parse::<i32>().ok());
        let at = at.unwrap_or(0) / scale / TWIP;
        // Both variants of a stop have the same position.
        if !(1..=31680).contains(&at) || stops.iter().any(|stop| stop.at == at) {
            continue;
        }
        let align = match item.attr(xml, "type")?.as_deref() {
            Some("RIGHT") => TabAlign::Right,
            Some("CENTER") => TabAlign::Center,
            Some("DECIMAL") => TabAlign::Decimal,
            _ => TabAlign::Left,
        };
        let leader = match item.attr(xml, "leader")?.as_deref() {
            None | Some("NONE") => None,
            Some("SOLID") => Some('_'),
            Some("DASH" | "LONG_DASH") => Some('-'),
            // shortcut: mixed, double and wavy lines are shown as dots, draw them when a document uses them
            Some(_) => Some('.'),
        };
        stops.push(TabStop { at, align, leader });
        if stops.len() == 64 {
            break;
        }
    }
    stops.sort_by_key(|stop| stop.at);
    Ok(stops)
}

fn paragraph_format(xml: &str, e: &Element) -> Result<ParagraphFormat, HwpxError> {
    let margins = variants(e, "margin");
    let twips = |name: &str| -> Result<i32, HwpxError> {
        for (margin, scale) in &margins {
            let Some(e) = child(margin, name) else {
                continue;
            };
            // The variant for other readers has the same length in HWP units.
            if e.attr(xml, "unit")?.as_deref() == Some("CHAR") {
                continue;
            }
            let value = number(xml, e)?.unwrap_or(0) / scale / TWIP;
            return Ok(value.clamp(-31680, 31680));
        }
        Ok(0)
    };
    let length = |name: &str| -> Result<Option<u32>, HwpxError> {
        Ok(Some(twips(name)?.max(0).unsigned_abs()))
    };
    let first = twips("intent")?;
    let mut line_spacing = None;
    if let Some((e, scale)) = variants(e, "lineSpacing").first() {
        let value = number(xml, e)?.unwrap_or(0).clamp(0, 316_800);
        let twips = (value / scale / TWIP).unsigned_abs();
        // shortcut: `BETWEEN_LINES` is shown as single lines, add it when a document uses it
        line_spacing = match e.attr(xml, "type")?.as_deref() {
            _ if value == 0 => None,
            Some("PERCENT") => Some(LineSpacing::Multiple(value.unsigned_abs() * 240 / 100)),
            Some("FIXED") => Some(LineSpacing::Exactly(twips.max(1))),
            Some("AT_LEAST") => Some(LineSpacing::AtLeast(twips)),
            _ => None,
        };
    }
    let align = child(e, "align").map(|a| a.attr(xml, "horizontal"));
    let align = match align.transpose()?.flatten().as_deref() {
        Some("LEFT") => Align::Left,
        Some("CENTER") => Align::Center,
        Some("RIGHT") => Align::Right,
        _ => Align::Justify,
    };
    let breaks = child(e, "breakSetting");
    let setting = |name: &str| -> Result<Option<String>, HwpxError> {
        Ok(breaks.map(|b| b.attr(xml, name)).transpose()?.flatten())
    };
    let on = |name: &str| -> Result<Option<bool>, HwpxError> {
        Ok(setting(name)?.map(|v| v == "1" || v == "true"))
    };
    Ok(ParagraphFormat {
        align: Some(align),
        space_before: length("prev")?,
        space_after: length("next")?,
        // Hangul moves the other lines in when the first one hangs out.
        indent_left: Some((twips("left")? - first.min(0)).max(0).unsigned_abs()),
        indent_right: length("right")?,
        first_line: Some(first),
        line_spacing,
        keep_next: on("keepWithNext")?,
        keep_lines: on("keepLines")?,
        page_break_before: on("pageBreakBefore")?,
        widow_control: on("widowOrphan")?,
        // Files of Hangul break lines inside of words with `KEEP_WORD` and between them with `BREAK_WORD`.
        break_words: setting("breakNonLatinWord")?.map(|v| v == "KEEP_WORD"),
        // They are in a list of their own.
        tabs: Vec::new(),
    })
}

/// Position of an attribute value in an opening tag.
fn attribute(tag: &str, name: &str) -> Option<Range<usize>> {
    let mut at = tag.find(char::is_whitespace)?;
    loop {
        let equals = at + tag[at..].find('=')?;
        let start = equals + tag[equals..].find(['"', '\''])? + 1;
        let end = start + tag[start..].find(&tag[start - 1..start])?;
        if tag[at..equals].trim() == name {
            return Some(start..end);
        }
        at = end + 1;
    }
}

pub fn with_attribute(tag: &str, name: &str, value: &str) -> String {
    let value = escape(value);
    let mut tag = tag.to_owned();
    match attribute(&tag, name) {
        Some(range) => tag.replace_range(range, &value),
        None => {
            let end = tag.len() - if tag.ends_with("/>") { 2 } else { 1 };
            tag.insert_str(end, &format!(" {name}=\"{value}\""));
        }
    }
    tag
}

/// Replaces parts of a text. The ranges must not overlap.
fn edited(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut text = text.to_owned();
    for (range, new) in edits.into_iter().rev() {
        text.replace_range(range, &new);
    }
    text
}

struct Added<T> {
    from: String,
    changes: T,
    id: String,
    xml: String,
}

/// Collects the formats a save needs.
pub struct Formats<'a> {
    header: &'a Header,
    root: Element<'a>,
    chars: Vec<Added<CharFormat>>,
    paragraphs: Vec<Added<ParagraphFormat>>,
    /// Language, name and id.
    fonts: Vec<(&'static str, String, String)>,
}

fn next_id<'i>(ids: impl Iterator<Item = &'i String>) -> String {
    let highest = ids.filter_map(|id| id.parse::<u32>().ok()).max();
    highest.map_or(0, |id| id.saturating_add(1)).to_string()
}

impl<'a> Formats<'a> {
    pub fn new(header: &'a Header) -> Result<Self, HwpxError> {
        Ok(Self {
            header,
            root: xml::parse(&header.xml)?,
            chars: Vec::new(),
            paragraphs: Vec::new(),
            fonts: Vec::new(),
        })
    }

    pub fn char(&mut self, from: &str, changes: &CharFormat) -> Result<String, HwpxError> {
        let mut added = self.chars.iter();
        if let Some(a) = added.find(|a| a.from == from && a.changes == *changes) {
            return Ok(a.id.clone());
        }
        let xml = &self.header.xml;
        let mut tag_changes = Vec::new();
        for (langs, font) in [
            (
                &[
                    ("HANGUL", "hangul"),
                    ("HANJA", "hanja"),
                    ("JAPANESE", "japanese"),
                ][..],
                &changes.east_asian_font,
            ),
            (&[("LATIN", "latin")][..], &changes.latin_font),
        ] {
            let Some(font) = font else { continue };
            for (lang, attr) in langs {
                tag_changes.push((*attr, self.font(lang, font)?));
            }
        }

        let all = entries(xml, &self.root, "charProperties")?;
        let source = all.iter().find(|(id, _)| id == from);
        let (_, source) = source.ok_or(HwpxError::Malformed("text has an unknown format"))?;
        let ids = self.chars.iter().map(|a| &a.id);
        let id = next_id(all.iter().map(|(id, _)| id).chain(ids));
        let prefix = split(source.name).0;

        let mut children: Vec<(&str, String)> = source
            .children
            .iter()
            .map(|c| (local(c), xml[c.span.clone()].to_owned()))
            .collect();
        let mut set = |name: &'static str, new: Option<String>| {
            // The order the schema requires.
            const ORDER: [&str; 9] = [
                "fontRef",
                "ratio",
                "spacing",
                "relSz",
                "offset",
                "italic",
                "bold",
                "underline",
                "strikeout",
            ];
            let rank = |name: &str| ORDER.iter().position(|o| *o == name).unwrap_or(ORDER.len());
            children.retain(|(n, _)| *n != name);
            if let Some(new) = new {
                let after = children.iter().position(|(n, _)| rank(n) > rank(name));
                children.insert(after.unwrap_or(children.len()), (name, new));
            }
        };
        if let Some(on) = changes.italic {
            set("italic", on.then(|| format!("<{prefix}italic/>")));
        }
        if let Some(on) = changes.bold {
            set("bold", on.then(|| format!("<{prefix}bold/>")));
        }
        if let Some(on) = changes.underline {
            let kind = if on { "BOTTOM" } else { "NONE" };
            let new =
                format!(r##"<{prefix}underline type="{kind}" shape="SOLID" color="#000000"/>"##);
            set("underline", Some(new));
        }
        if let Some(on) = changes.strike {
            let shape = if on { "SOLID" } else { "NONE" };
            let new = format!(r##"<{prefix}strikeout shape="{shape}" color="#000000"/>"##);
            set("strikeout", Some(new));
        }
        if !tag_changes.is_empty() {
            let old = child(source, "fontRef").map(|e| &xml[e.span.clone()]);
            let mut tag = old
                .ok_or(HwpxError::Malformed("a format has no font"))?
                .to_owned();
            for (attr, id) in tag_changes {
                tag = with_attribute(&tag, attr, &id);
            }
            set("fontRef", Some(tag));
        }

        let mut tag = with_attribute(&opening(xml, source), "id", &id);
        if let Some(size) = changes.half_points {
            tag = with_attribute(&tag, "height", &(size * 50).to_string());
        }
        if let Some(color) = changes.color {
            tag = with_attribute(&tag, "textColor", &format!("#{color:06X}"));
        }
        let children: String = children.into_iter().map(|(_, xml)| xml).collect();
        self.chars.push(Added {
            from: from.to_owned(),
            changes: changes.clone(),
            id: id.clone(),
            xml: format!("{tag}{children}</{}>", source.name),
        });
        Ok(id)
    }

    fn font(&mut self, lang: &'static str, name: &str) -> Result<String, HwpxError> {
        let mut added = self.fonts.iter();
        if let Some((_, _, id)) = added.find(|(l, n, _)| *l == lang && n == name) {
            return Ok(id.clone());
        }
        let xml = &self.header.xml;
        let face = self.font_face(lang)?;
        let mut ids = Vec::new();
        for font in &face.children {
            let Some(id) = font.attr(xml, "id")? else {
                continue;
            };
            if font.attr(xml, "face")?.as_deref() == Some(name) {
                return Ok(id);
            }
            ids.push(id);
        }
        let added = self.fonts.iter().filter(|(l, ..)| *l == lang);
        let id = next_id(ids.iter().chain(added.map(|(_, _, id)| id)));
        self.fonts.push((lang, name.to_owned(), id.clone()));
        Ok(id)
    }

    fn font_face(&self, lang: &str) -> Result<&Element<'a>, HwpxError> {
        for face in find(&self.root, "fontfaces").map_or(&[][..], |f| &f.children) {
            let found = face.attr(&self.header.xml, "lang")?;
            if found.as_deref() == Some(lang) && !face.is_empty_tag() {
                return Ok(face);
            }
        }
        Err(HwpxError::Malformed("the font list is incomplete"))
    }

    pub fn paragraph(&mut self, from: &str, changes: ParagraphFormat) -> Result<String, HwpxError> {
        let mut added = self.paragraphs.iter();
        if let Some(a) = added.find(|a| a.from == from && a.changes == changes) {
            return Ok(a.id.clone());
        }
        let xml = &self.header.xml;
        let all = entries(xml, &self.root, "paraProperties")?;
        let source = all.iter().find(|(id, _)| id == from);
        let (_, source) =
            source.ok_or(HwpxError::Malformed("a paragraph has an unknown format"))?;
        let ids = self.paragraphs.iter().map(|a| &a.id);
        let id = next_id(all.iter().map(|(id, _)| id).chain(ids));

        let at = source.span.start;
        let mut edits = vec![(
            0..source.content.start - at,
            with_attribute(&opening(xml, source), "id", &id),
        )];
        // Fails instead of losing a change that has no place in the source.
        let mut edit = |e: Option<&Element>, values: &[(&str, &str)]| {
            let e = e.ok_or(HwpxError::Malformed("a paragraph format is incomplete"))?;
            let tag = &xml[e.span.start..e.content.start];
            let tag = values.iter().fold(tag.to_owned(), |tag, (name, v)| {
                with_attribute(&tag, name, v)
            });
            edits.push((e.span.start - at..e.content.start - at, tag));
            Ok::<_, HwpxError>(())
        };
        if let Some(align) = changes.align {
            let align = match align {
                Align::Left => "LEFT",
                Align::Center => "CENTER",
                Align::Right => "RIGHT",
                Align::Justify => "JUSTIFY",
            };
            edit(child(source, "align"), &[("horizontal", align)])?;
        }
        let old = self.header.paragraphs.get(from).cloned();
        let new = old.unwrap_or_default().with(changes.clone());
        let left = new.indent_left.unwrap_or(0) as i32;
        // The file has no negative margins. Layout does not let the first line hang out further either.
        let first = new.first_line.unwrap_or(0).max(-left);
        let lengths = [
            (
                changes.first_line.is_some() || changes.indent_left.is_some(),
                "intent",
                first,
            ),
            (
                changes.first_line.is_some() || changes.indent_left.is_some(),
                "left",
                left + first.min(0),
            ),
            (
                changes.indent_right.is_some(),
                "right",
                new.indent_right.unwrap_or(0) as i32,
            ),
            (
                changes.space_before.is_some(),
                "prev",
                new.space_before.unwrap_or(0) as i32,
            ),
            (
                changes.space_after.is_some(),
                "next",
                new.space_after.unwrap_or(0) as i32,
            ),
        ];
        let margins = variants(source, "margin");
        for (_, name, value) in lengths.into_iter().filter(|(is_changed, ..)| *is_changed) {
            if margins.is_empty() {
                edit(None, &[])?;
            }
            for (margin, scale) in &margins {
                let value = (value * TWIP * scale).to_string();
                edit(
                    child(margin, name),
                    &[("value", &value), ("unit", "HWPUNIT")],
                )?;
            }
        }
        if let Some(spacing) = changes.line_spacing {
            let places = variants(source, "lineSpacing");
            if places.is_empty() {
                edit(None, &[])?;
            }
            for (e, scale) in places {
                let length = |v: u32| v as i32 * TWIP * scale;
                let (kind, value) = match spacing {
                    LineSpacing::Multiple(v) => ("PERCENT", ((v * 100 + 120) / 240) as i32),
                    LineSpacing::AtLeast(v) => ("AT_LEAST", length(v)),
                    LineSpacing::Exactly(v) => ("FIXED", length(v)),
                };
                let value = value.to_string();
                edit(
                    Some(e),
                    &[("type", kind), ("value", &value), ("unit", "HWPUNIT")],
                )?;
            }
        }
        self.paragraphs.push(Added {
            from: from.to_owned(),
            changes,
            id: id.clone(),
            xml: edited(&xml[source.span.clone()], edits),
        });
        Ok(id)
    }

    /// The header with the new formats, or `None` when there are none.
    pub fn finish(self) -> Result<Option<String>, HwpxError> {
        let xml = &self.header.xml;
        let mut edits = Vec::new();
        let mut add = |list: &Element, count: &str, new: Vec<String>| {
            if new.is_empty() {
                return;
            }
            let total = (list.children.len() + new.len()).to_string();
            let tag = &xml[list.span.start..list.content.start];
            edits.push((
                list.span.start..list.content.start,
                with_attribute(tag, count, &total),
            ));
            edits.push((list.content.end..list.content.end, new.concat()));
        };
        if let Some(list) = find(&self.root, "charProperties") {
            let new = self.chars.iter().map(|a| a.xml.clone()).collect();
            add(list, "itemCnt", new);
        }
        if let Some(list) = find(&self.root, "paraProperties") {
            let new = self.paragraphs.iter().map(|a| a.xml.clone()).collect();
            add(list, "itemCnt", new);
        }
        for lang in ["HANGUL", "LATIN", "HANJA", "JAPANESE"] {
            let new: Vec<_> = self.fonts.iter().filter(|(l, ..)| *l == lang).collect();
            if new.is_empty() {
                continue;
            }
            let face = self.font_face(lang)?;
            let prefix = split(face.name).0;
            let font = |(_, name, id): &&(&str, String, String)| {
                let name = escape(name.as_str());
                format!(r#"<{prefix}font id="{id}" face="{name}" type="TTF" isEmbedded="0"/>"#)
            };
            add(face, "fontCnt", new.iter().map(font).collect());
        }
        Ok((!edits.is_empty()).then(|| edited(xml, edits)))
    }
}

/// The opening tag, also for an element without content.
pub fn opening(xml: &str, e: &Element) -> String {
    let tag = &xml[e.span.start..e.content.start];
    match tag.strip_suffix("/>") {
        Some(tag) => format!("{tag}>"),
        None => tag.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_superscripts() {
        let read = |children: &str| {
            let xml = format!(r#"<h:charPr id="0" height="1000">{children}</h:charPr>"#);
            let e = xml::parse(&xml).unwrap();
            char_format(&xml, &e, &BTreeMap::new()).unwrap().script
        };
        assert_eq!(read("<h:supscript/>"), Some(Script::Super));
        assert_eq!(read("<h:subscript/>"), Some(Script::Sub));
        assert_eq!(read(""), Some(Script::Normal));
    }

    #[test]
    fn reads_tab_stops() {
        let xml = r#"<h:tabPr id="1"><p:switch><p:case><h:tabItem pos="40000" type="RIGHT" leader="DASH" unit="HWPUNIT"/></p:case><p:default><h:tabItem pos="80000" type="RIGHT" leader="DASH"/></p:default></p:switch><h:tabItem pos="8000" type="LEFT" leader="NONE"/><h:tabItem pos="-8000" type="LEFT" leader="NONE"/></h:tabPr>"#;
        let e = xml::parse(xml).unwrap();
        let stops = tab_stops(xml, &e).unwrap();
        let stops: Vec<_> = stops.iter().map(|s| (s.at, s.align, s.leader)).collect();
        assert_eq!(
            stops,
            [
                (800, TabAlign::Left, None),
                (8000, TabAlign::Right, Some('-'))
            ]
        );
    }

    #[test]
    fn reads_cell_borders_and_fills() {
        let xml = r##"<h:borderFill id="1"><h:leftBorder type="NONE" width="0.1 mm" color="#000000"/>
            <h:topBorder type="SOLID" width="0.4 mm" color="#315F97"/>
            <c:fillBrush><c:winBrush faceColor="#DFE6F7"/></c:fillBrush></h:borderFill>"##;
        let e = xml::parse(xml).unwrap();
        let (borders, fill) = border_fill(xml, &e).unwrap();
        let top = Border {
            width: 113,
            color: 0x315F97,
        };
        assert_eq!((borders.left, borders.top), (None, Some(top)));
        assert_eq!(fill, Some(0xDFE6F7));
        let plain = xml.replace("#DFE6F7", "none");
        let e = xml::parse(&plain).unwrap();
        assert_eq!(border_fill(&plain, &e).unwrap().1, None);
    }
}
