//! Character formatting from `styles.xml` and run properties, for display.

use std::collections::{BTreeMap, BTreeSet};

use model::{CharFormat, Styles};

use crate::{
    DocxError, split,
    xml::{self, Element},
};

/// Formats of the style sheet with inheritance resolved.
#[derive(Default)]
pub struct StyleSheet {
    pub styles: Styles,
    characters: BTreeMap<String, CharFormat>,
}

struct Style {
    based_on: Option<String>,
    format: CharFormat,
}

impl StyleSheet {
    pub fn read(xml: &str) -> Result<Self, DocxError> {
        let root = xml::parse(xml)?;
        let w = split(root.name).0;
        let name = |local: &str| format!("{w}{local}");
        let defaults = root
            .child(&name("docDefaults"))
            .and_then(|e| e.child(&name("rPrDefault")))
            .and_then(|e| e.child(&name("rPr")))
            .map(|e| char_format(xml, w, e))
            .transpose()?
            .unwrap_or_default();

        let mut paragraphs = BTreeMap::new();
        let mut characters = BTreeMap::new();
        let mut default_id = None;
        for element in root.children.iter().filter(|e| e.name == name("style")) {
            let Some(id) = element.attr(xml, &name("styleId"))? else {
                continue;
            };
            let styles = match element.attr(xml, &name("type"))?.as_deref() {
                Some("character") => &mut characters,
                None | Some("paragraph") => {
                    if is_on(
                        element
                            .attr(xml, &name("default"))?
                            .as_deref()
                            .unwrap_or("0"),
                    ) {
                        default_id = Some(id.clone());
                    }
                    &mut paragraphs
                }
                // shortcut: table styles are not read, resolve them when tables show their design
                _ => continue,
            };
            let based_on = match element.child(&name("basedOn")) {
                Some(e) => e.attr(xml, &name("val"))?,
                None => None,
            };
            let format = match element.child(&name("rPr")) {
                Some(e) => char_format(xml, w, e)?,
                None => CharFormat::default(),
            };
            styles.insert(id, Style { based_on, format });
        }
        let resolved = |styles: &BTreeMap<String, Style>, base: CharFormat| {
            let formats = styles
                .keys()
                .map(|id| (id.clone(), inherit(styles, id, base)));
            formats.collect::<BTreeMap<_, _>>()
        };
        let paragraphs = resolved(&paragraphs, defaults);
        Ok(Self {
            styles: Styles {
                default: default_id
                    .and_then(|id| paragraphs.get(&id).copied())
                    .unwrap_or(defaults),
                paragraphs,
                runs: BTreeMap::new(),
            },
            characters: resolved(&characters, CharFormat::default()),
        })
    }

    /// The format of a run: its character style and what it sets itself.
    // shortcut: bold in both a paragraph and a character style stays bold where Word turns it off, combine them when a document shows it
    pub fn run(&self, xml: &str, w: &str, properties: &Element) -> Result<CharFormat, DocxError> {
        let style = match properties.child(&format!("{w}rStyle")) {
            Some(e) => e.attr(xml, &format!("{w}val"))?,
            None => None,
        };
        let style = style.and_then(|id| self.characters.get(&id).copied());
        Ok(style
            .unwrap_or_default()
            .with(char_format(xml, w, properties)?))
    }
}

fn inherit(styles: &BTreeMap<String, Style>, id: &str, base: CharFormat) -> CharFormat {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut next = Some(id);
    // A broken file can have styles that are based on each other.
    while let Some(id) = next.filter(|id| seen.insert(*id)) {
        let Some(style) = styles.get(id) else { break };
        chain.push(style.format);
        next = style.based_on.as_deref();
    }
    chain.into_iter().rev().fold(base, CharFormat::with)
}

fn is_on(value: &str) -> bool {
    !matches!(value, "0" | "false" | "off" | "none")
}

fn char_format(xml: &str, w: &str, properties: &Element) -> Result<CharFormat, DocxError> {
    let mut format = CharFormat::default();
    for e in &properties.children {
        let Some(local) = e.name.strip_prefix(w) else {
            continue;
        };
        if !matches!(
            local,
            "b" | "i" | "u" | "strike" | "dstrike" | "color" | "sz"
        ) {
            continue;
        }
        let value = e.attr(xml, &format!("{w}val"))?;
        let on = is_on(value.as_deref().unwrap_or("1"));
        match local {
            "b" => format.bold = Some(on),
            "i" => format.italic = Some(on),
            "u" => format.underline = Some(on),
            "strike" | "dstrike" => format.strike = Some(on || format.strike == Some(true)),
            "color" => {
                format.color = value.and_then(|v| match v.as_str() {
                    "auto" => Some(0),
                    hex if hex.len() == 6 => u32::from_str_radix(hex, 16).ok(),
                    _ => None,
                });
            }
            // The range Word allows.
            _ => {
                format.half_points = value
                    .and_then(|v| v.parse::<u32>().ok())
                    .map(|v| v.clamp(2, 3276));
            }
        }
    }
    Ok(format)
}

/// Children of run properties in the order the schema requires.
const ORDER: [&str; 39] = [
    "rStyle",
    "rFonts",
    "b",
    "bCs",
    "i",
    "iCs",
    "caps",
    "smallCaps",
    "strike",
    "dstrike",
    "outline",
    "shadow",
    "emboss",
    "imprint",
    "noProof",
    "snapToGrid",
    "vanish",
    "webHidden",
    "color",
    "spacing",
    "w",
    "kern",
    "position",
    "sz",
    "szCs",
    "highlight",
    "u",
    "effect",
    "bdr",
    "shd",
    "fitText",
    "vertAlign",
    "rtl",
    "cs",
    "em",
    "lang",
    "eastAsianLayout",
    "specVanish",
    "oMath",
];

/// The run properties `source`, which may be empty, with `changes` written into them.
pub fn run_properties(w: &str, source: &str, changes: CharFormat) -> Result<String, DocxError> {
    let element = |name, value: String| (name, format!("<{w}{name} {w}val=\"{value}\"/>"));
    let switch = |name, on: Option<bool>| on.map(|on| element(name, u8::from(on).to_string()));
    let underline = |on| if on { "single" } else { "none" };
    let new: Vec<(&str, String)> = [
        switch("b", changes.bold),
        switch("i", changes.italic),
        switch("strike", changes.strike),
        changes.color.map(|c| element("color", format!("{c:06X}"))),
        changes.half_points.map(|v| element("sz", v.to_string())),
        changes
            .underline
            .map(|on| element("u", underline(on).into())),
    ]
    .into_iter()
    .flatten()
    .collect();
    if new.is_empty() {
        return Ok(source.to_owned());
    }
    let rank = |name: &str| match name.strip_prefix(w).unwrap_or(name) {
        "rPrChange" => ORDER.len() + 1,
        local => ORDER
            .iter()
            .position(|o| *o == local)
            .unwrap_or(ORDER.len()),
    };
    let mut all: Vec<(usize, &str)> = Vec::new();
    if !source.is_empty() {
        for child in xml::parse(source)?.children {
            let local = child.name.strip_prefix(w).unwrap_or("");
            let replaced = new.iter().any(|(name, _)| *name == local)
                || local == "dstrike" && changes.strike.is_some();
            if !replaced {
                all.push((rank(child.name), &source[child.span]));
            }
        }
    }
    all.extend(
        new.iter()
            .map(|(name, xml)| (rank(&format!("{w}{name}")), xml.as_str())),
    );
    all.sort_by_key(|(rank, _)| *rank);
    let children: String = all.into_iter().map(|(_, xml)| xml).collect();
    Ok(format!("<{w}rPr>{children}</{w}rPr>"))
}
