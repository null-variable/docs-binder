//! `DocInfo`: the formats of a document, which become `header.xml`.

use std::iter::once;

use crate::{
    NAMESPACES, XML,
    record::{Record, escaped, flag, i32_at, text_at, u8_at, u16_at, u32_at},
};

/// Formats are referred to with 16 bits.
const MAX_ENTRIES: usize = 1 << 16;

pub struct Binary {
    pub stream: String,
    pub extension: String,
    /// `None` when it is like the rest of the file.
    pub compressed: Option<bool>,
}

const LINES: [&str; 17] = [
    "SOLID",
    "DASH",
    "DOT",
    "DASH_DOT",
    "DASH_DOT_DOT",
    "LONG_DASH",
    "CIRCLE",
    "DOUBLE_SLIM",
    "SLIM_THICK",
    "THICK_SLIM",
    "SLIM_THICK_SLIM",
    "WAVE",
    "DOUBLEWAVE",
    "THICK3D",
    "THICK3DREVERSELI",
    "3D",
    "REVERSE3D",
];
/// In millimeters.
const WIDTHS: [&str; 16] = [
    "0.1", "0.12", "0.15", "0.2", "0.25", "0.3", "0.4", "0.5", "0.6", "0.7", "1.0", "1.5", "2.0",
    "3.0", "4.0", "5.0",
];
pub const NUMBERS: [&str; 15] = [
    "DIGIT",
    "CIRCLED_DIGIT",
    "ROMAN_CAPITAL",
    "ROMAN_SMALL",
    "LATIN_CAPITAL",
    "LATIN_SMALL",
    "CIRCLED_LATIN_CAPITAL",
    "CIRCLED_LATIN_SMALL",
    "HANGUL_SYLLABLE",
    "CIRCLED_HANGUL_SYLLABLE",
    "HANGUL_JAMO",
    "CIRCLED_HANGUL_JAMO",
    "HANGUL_PHONETIC",
    "IDEOGRAPH",
    "CIRCLED_IDEOGRAPH",
];
const SCRIPTS: [&str; 7] = [
    "hangul", "latin", "hanja", "japanese", "other", "symbol", "user",
];

/// The name of a value, or the first one when it is unknown.
pub fn name(names: &[&'static str], value: u32) -> &'static str {
    names.get(value as usize).unwrap_or(&names[0])
}

/// A kind of line where 0 is none.
pub fn line(kind: u8) -> &'static str {
    match kind {
        0 => "NONE",
        kind => name(&LINES, u32::from(kind) - 1),
    }
}

pub fn color(value: u32) -> String {
    if value == u32::MAX {
        return "none".into();
    }
    let [r, g, b, _] = value.to_le_bytes();
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn entries<'e, 'a>(info: &'e [Record<'a>], tag: u32) -> impl Iterator<Item = &'e Record<'a>> {
    let all = info.iter().flat_map(|r| once(r).chain(&r.children));
    all.filter(move |r| r.tag == tag).take(MAX_ENTRIES)
}

/// Files in the document in the order that pictures count them, `None` for those stored elsewhere.
pub fn binaries(info: &[Record]) -> impl Iterator<Item = Option<Binary>> {
    entries(info, 2).map(|r| {
        let flags = u16_at(r.data, 0);
        // Pictures and embedded objects, but not links to files.
        if !matches!(flags & 0xF, 1 | 2) {
            return None;
        }
        let extension = text_at(r.data, &mut 4);
        let stream = format!("/BinData/BIN{:04X}.{extension}", u16_at(r.data, 2));
        let mut extension = extension.to_ascii_lowercase();
        extension.retain(|c| c.is_ascii_alphanumeric());
        Some(Binary {
            stream,
            extension,
            compressed: match flags >> 4 & 3 {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            },
        })
    })
}

fn list(name: &str, entries: impl Iterator<Item = String>) -> String {
    let entries: Vec<_> = entries.collect();
    let (count, entries) = (entries.len(), entries.concat());
    format!(r#"<hh:{name} itemCnt="{count}">{entries}</hh:{name}>"#)
}

pub fn header(info: &[Record], sections: usize) -> String {
    let start = entries(info, 0).next().map_or(&[][..], |r| r.data);
    let start = |i: usize| u16_at(start, i * 2).max(1);
    let begin = format!(
        r#"<hh:beginNum page="{}" footnote="{}" endnote="{}" pic="{}" tbl="{}" equation="{}"/>"#,
        start(1),
        start(2),
        start(3),
        start(4),
        start(5),
        start(6)
    );

    let counts = entries(info, 1).next().map_or(&[][..], |r| r.data);
    let mut faces = entries(info, 3);
    let faces = SCRIPTS.iter().enumerate().map(|(i, script)| {
        let count = u32_at(counts, (i + 1) * 4) as usize;
        let fonts: Vec<_> = faces
            .by_ref()
            .take(count)
            .enumerate()
            .map(|(id, face)| {
                let face = escaped(&text_at(face.data, &mut 1));
                format!(r#"<hh:font id="{id}" face="{face}" type="TTF" isEmbedded="0"/>"#)
            })
            .collect();
        let (lang, count, fonts) = (script.to_uppercase(), fonts.len(), fonts.concat());
        format!(r#"<hh:fontface lang="{lang}" fontCnt="{count}">{fonts}</hh:fontface>"#)
    });
    let lists = [
        list("fontfaces", faces),
        list("borderFills", numbered(info, 4, 1, border_fill)),
        list("charProperties", numbered(info, 5, 0, char_shape)),
        list("tabProperties", numbered(info, 6, 0, tabs)),
        list("numberings", numbered(info, 7, 1, numbering)),
        list("bullets", numbered(info, 8, 1, bullet)),
        list("paraProperties", numbered(info, 9, 0, paragraph_shape)),
        list("styles", numbered(info, 10, 0, style)),
    ];
    let lists = lists.concat();
    format!(
        r#"{XML}<hh:head {NAMESPACES} version="1.4" secCnt="{sections}">{begin}<hh:refList>{lists}</hh:refList></hh:head>"#
    )
}

/// Entries with their ids, some of which start at 1.
fn numbered(
    info: &[Record],
    tag: u32,
    first: usize,
    write: fn(usize, &[u8]) -> String,
) -> impl Iterator<Item = String> {
    let entries = entries(info, tag).enumerate();
    entries.map(move |(i, r)| write(first + i, r.data))
}

// shortcut: gradients and pictures behind cells are left out, write them when the HWPX codec reads them
fn border_fill(id: usize, data: &[u8]) -> String {
    let sides = ["leftBorder", "rightBorder", "topBorder", "bottomBorder"];
    let sides: String = sides
        .iter()
        .enumerate()
        .map(|(i, side)| {
            let at = 2 + i * 6;
            let (kind, color) = (line(u8_at(data, at)), color(u32_at(data, at + 2)));
            let width = name(&WIDTHS, u8_at(data, at + 1).into());
            format!(r#"<hh:{side} type="{kind}" width="{width} mm" color="{color}"/>"#)
        })
        .collect();
    let mut fill = String::new();
    if u32_at(data, 32) & 1 != 0 {
        let (face, hatch) = (color(u32_at(data, 36)), color(u32_at(data, 40)));
        fill = format!(
            r#"<hc:fillBrush><hc:winBrush faceColor="{face}" hatchColor="{hatch}" alpha="0"/></hc:fillBrush>"#
        );
    }
    format!(
        r#"<hh:borderFill id="{id}" threeD="0" shadow="0" centerLine="NONE" breakCellSeparateLine="0">{sides}{fill}</hh:borderFill>"#
    )
}

fn char_shape(id: usize, data: &[u8]) -> String {
    let flags = u32_at(data, 46);
    let by_script = |name: &str, value: &dyn Fn(usize) -> i32| {
        let values = SCRIPTS.iter().enumerate();
        let values: String = values
            .map(|(i, script)| format!(r#" {script}="{}""#, value(i)))
            .collect();
        format!("<hh:{name}{values}/>")
    };
    let signed = |at: usize| i32::from(u8_at(data, at) as i8);
    let mut looks = [
        by_script("fontRef", &|i| u16_at(data, i * 2).into()),
        by_script("ratio", &|i| u8_at(data, 14 + i).into()),
        by_script("spacing", &|i| signed(21 + i)),
        by_script("relSz", &|i| u8_at(data, 28 + i).into()),
        by_script("offset", &|i| signed(35 + i)),
    ]
    .concat();
    for (bit, name) in [(0, "italic"), (1, "bold")] {
        if flag(flags, bit) == 1 {
            looks.push_str(&format!("<hh:{name}/>"));
        }
    }
    let kind = name(&["NONE", "BOTTOM", "CENTER", "TOP"], flags >> 2 & 3);
    let (shape, under) = (name(&LINES, flags >> 4 & 0xF), color(u32_at(data, 56)));
    looks.push_str(&format!(
        r#"<hh:underline type="{kind}" shape="{shape}" color="{under}"/>"#
    ));
    let shape = match flags >> 18 & 7 {
        0 => "NONE",
        _ => name(&LINES, flags >> 26 & 0xF),
    };
    let strike = color(u32_at(data, 70));
    looks.push_str(&format!(
        r#"<hh:strikeout shape="{shape}" color="{strike}"/>"#
    ));
    for (bit, name) in [
        (13, "emboss"),
        (14, "engrave"),
        (15, "supscript"),
        (16, "subscript"),
    ] {
        if flag(flags, bit) == 1 {
            looks.push_str(&format!("<hh:{name}/>"));
        }
    }
    let height = i32_at(data, 42).max(0);
    let (text, shade) = (color(u32_at(data, 52)), color(u32_at(data, 60)));
    let (spaces, kerning, fill) = (flag(flags, 25), flag(flags, 30), u16_at(data, 68));
    format!(
        r#"<hh:charPr id="{id}" height="{height}" textColor="{text}" shadeColor="{shade}" useFontSpace="{spaces}" useKerning="{kerning}" symMark="NONE" borderFillIDRef="{fill}">{looks}</hh:charPr>"#
    )
}

fn tabs(id: usize, data: &[u8]) -> String {
    let flags = u32_at(data, 0);
    let (stops, _) = data.get(8..).unwrap_or_default().as_chunks::<8>();
    let stops = stops.iter().take(u32_at(data, 4) as usize).map(|stop| {
        let kind = name(&["LEFT", "RIGHT", "CENTER", "DECIMAL"], stop[4].into());
        let (at, leader) = (u32_at(stop, 0), line(stop[5]));
        format!(r#"<hh:tabItem pos="{at}" type="{kind}" leader="{leader}"/>"#)
    });
    let stops: String = stops.collect();
    let (left, right) = (flag(flags, 0), flag(flags, 1));
    format!(r#"<hh:tabPr id="{id}" autoTabLeft="{left}" autoTabRight="{right}">{stops}</hh:tabPr>"#)
}

/// How numbers or bullets of a level look.
fn paragraph_head(data: &[u8], level: usize, start: u32, text: &str) -> String {
    let flags = u32_at(data, 0);
    let align = name(&["LEFT", "CENTER", "RIGHT"], flags & 3);
    let (own_width, indents) = (flag(flags, 2), flag(flags, 3));
    let offset = name(&["PERCENT", "HWPUNIT"], flag(flags, 4));
    let numbers = name(&NUMBERS, flags >> 5 & 0xF);
    let (width, gap, char) = (u16_at(data, 4), u16_at(data, 6), u32_at(data, 8));
    let text = escaped(text);
    format!(
        r#"<hh:paraHead start="{start}" level="{level}" align="{align}" useInstWidth="{own_width}" autoIndent="{indents}" widthAdjust="{width}" textOffsetType="{offset}" textOffset="{gap}" numFormat="{numbers}" charPrIDRef="{char}" checkable="0">{text}</hh:paraHead>"#
    )
}

fn numbering(id: usize, data: &[u8]) -> String {
    let mut levels = Vec::new();
    let mut at = 0;
    // The last three levels came later and stand behind the start numbers of the others.
    for count in [7, 3] {
        let first = levels.len();
        for _ in 0..count {
            let head = data.get(at..).unwrap_or_default();
            at += 12;
            levels.push((head, text_at(data, &mut at), 1));
        }
        if count == 7 {
            at += 2;
        }
        for level in &mut levels[first..] {
            level.2 = if at + 4 <= data.len() {
                u32_at(data, at)
            } else {
                1
            };
            at += 4;
        }
        if at >= data.len() {
            break;
        }
    }
    let levels = levels.iter().enumerate();
    let levels: String = levels
        .map(|(i, (head, text, start))| paragraph_head(head, i + 1, *start, text))
        .collect();
    format!(r#"<hh:numbering id="{id}" start="0">{levels}</hh:numbering>"#)
}

fn bullet(id: usize, data: &[u8]) -> String {
    let char = escaped(&String::from_utf16_lossy(&[u16_at(data, 12)]));
    let head = paragraph_head(data, 1, 1, "");
    format!(r#"<hh:bullet id="{id}" char="{char}" useImage="0">{head}</hh:bullet>"#)
}

fn paragraph_shape(id: usize, data: &[u8]) -> String {
    let flags = u32_at(data, 0);
    let aligns = [
        "JUSTIFY",
        "LEFT",
        "RIGHT",
        "CENTER",
        "DISTRIBUTE",
        "DISTRIBUTE_SPACE",
    ];
    let align = name(&aligns, flags >> 2 & 7);
    let vertical = name(&["BASELINE", "TOP", "CENTER", "BOTTOM"], flags >> 20 & 3);
    let kind = name(&["NONE", "OUTLINE", "NUMBER", "BULLET"], flags >> 23 & 3);
    let (level, list) = (flags >> 25 & 7, u16_at(data, 30));
    let latin = name(&["KEEP_WORD", "HYPHENATION", "BREAK_WORD"], flags >> 5 & 3);
    // Hangul calls it `KEEP_WORD` when lines break inside of words.
    let other = name(&["BREAK_WORD", "KEEP_WORD"], flag(flags, 7));
    let [widow, next, lines, page] = [16, 17, 18, 19].map(|bit| flag(flags, bit));
    let length = |name: &str, at: usize| {
        let value = i32_at(data, at);
        format!(r#"<hc:{name} value="{value}" unit="HWPUNIT"/>"#)
    };
    let margins = [
        length("intent", 12),
        length("left", 4),
        length("right", 8),
        length("prev", 16),
        length("next", 20),
    ]
    .concat();
    // Versions before 5.0.2.5 had only the first place.
    let (kind_of_spacing, spacing) = if data.len() >= 54 {
        (u32_at(data, 46) & 0x1F, i32_at(data, 50))
    } else {
        (flags & 3, i32_at(data, 24))
    };
    let kinds = ["PERCENT", "FIXED", "BETWEEN_LINES", "AT_LEAST"];
    let kind_of_spacing = name(&kinds, kind_of_spacing);
    let border = u16_at(data, 32);
    let [left, right, top, bottom] = [34, 36, 38, 40].map(|at| u16_at(data, at) as i16);
    let more = u32_at(data, 42);
    let (tab, condense) = (u16_at(data, 28), flags >> 9 & 0x7F);
    let (grid, font_height) = (flag(flags, 8), flag(flags, 22));
    let (english, numbers) = (flag(more, 4), flag(more, 5));
    let (connect, ignores) = (flag(flags, 28), flag(flags, 29));
    format!(
        r#"<hh:paraPr id="{id}" tabPrIDRef="{tab}" condense="{condense}" fontLineHeight="{font_height}" snapToGrid="{grid}" suppressLineNumbers="0" checked="0"><hh:align horizontal="{align}" vertical="{vertical}"/><hh:heading type="{kind}" idRef="{list}" level="{level}"/><hh:breakSetting breakLatinWord="{latin}" breakNonLatinWord="{other}" widowOrphan="{widow}" keepWithNext="{next}" keepLines="{lines}" pageBreakBefore="{page}" lineWrap="BREAK"/><hh:autoSpacing eAsianEng="{english}" eAsianNum="{numbers}"/><hh:margin>{margins}</hh:margin><hh:lineSpacing type="{kind_of_spacing}" value="{spacing}" unit="HWPUNIT"/><hh:border borderFillIDRef="{border}" offsetLeft="{left}" offsetRight="{right}" offsetTop="{top}" offsetBottom="{bottom}" connect="{connect}" ignoreMargin="{ignores}"/></hh:paraPr>"#
    )
}

fn style(id: usize, data: &[u8]) -> String {
    let mut at = 0;
    let own = escaped(&text_at(data, &mut at));
    let english = escaped(&text_at(data, &mut at));
    let kind = name(&["PARA", "CHAR"], u32::from(u8_at(data, at)) & 7);
    let (next, lang) = (u8_at(data, at + 1), u16_at(data, at + 2));
    let (paragraph, char) = (u16_at(data, at + 4), u16_at(data, at + 6));
    format!(
        r#"<hh:style id="{id}" type="{kind}" name="{own}" engName="{english}" paraPrIDRef="{paragraph}" charPrIDRef="{char}" nextStyleIDRef="{next}" langID="{lang}" lockForm="0"/>"#
    )
}
