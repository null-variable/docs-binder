//! Formatting from `styles.xml`, paragraph and run properties, for display.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use model::{
    Align, Border, CellAlign, CellBorders, CellMargins, CharFormat, LineSpacing, ParagraphFormat,
    Script, Styles, TabAlign, TabStop,
};
use quick_xml::escape::escape;

use codec_opc::xml::{self, Element};

use crate::{
    DocxError,
    numbering::{ListPlace, Numbering, number_style},
    split,
};

/// Formats of the style sheet with inheritance resolved.
#[derive(Clone, Default)]
pub struct StyleSheet {
    pub styles: Styles,
    pub characters: BTreeMap<String, CharFormat>,
    /// What paragraph styles set, without the document defaults.
    pub own_layouts: BTreeMap<String, ParagraphFormat>,
    /// The lists that paragraph styles put their paragraphs in.
    pub list_places: BTreeMap<String, ListPlace>,
    own_formats: BTreeMap<String, CharFormat>,
    defaults: CharFormat,
    tables: BTreeMap<String, TableStyle>,
    /// For tables without a known style.
    default_table: TableStyle,
    pub theme: Theme,
    /// Places in `Styles::running` by the id of the relationship.
    pub running: BTreeMap<String, usize>,
    /// Even pages have their own headers and footers.
    pub has_even: bool,
}

/// Formatting of a table or a cell. `None` leaves the value of the level below.
#[derive(Clone, Default)]
pub struct TableFormat {
    /// Top, right, bottom and left, then between rows and between columns.
    borders: [Option<Option<Border>>; 6],
    /// Top, right, bottom and left.
    margins: [Option<u32>; 4],
    fill: Option<Option<u32>>,
    pub align: Option<CellAlign>,
    pub layout: ParagraphFormat,
    pub text: CharFormat,
}

/// A table style: formats for the whole table and for parts of it such as `firstRow`.
#[derive(Clone, Default)]
struct TableStyle {
    whole: TableFormat,
    parts: BTreeMap<String, TableFormat>,
    /// Rows and columns in one band.
    bands: [Option<usize>; 2],
}

impl TableStyle {
    fn with(mut self, over: Self) -> Self {
        for (name, part) in over.parts {
            let base = self.parts.remove(&name).unwrap_or_default();
            self.parts.insert(name, base.with(part));
        }
        Self {
            whole: self.whole.with(over.whole),
            parts: self.parts,
            bands: std::array::from_fn(|i| over.bands[i].or(self.bands[i])),
        }
    }
}

/// How a table looks: its style, the parts of the style it uses and what it sets itself.
#[derive(Default)]
pub struct TableDesign {
    style: TableStyle,
    own: TableFormat,
    first_row: bool,
    last_row: bool,
    first_column: bool,
    last_column: bool,
    no_rows: bool,
    no_columns: bool,
}

/// Where a cell is in its table.
#[derive(Clone, Copy)]
pub struct Place {
    pub row: usize,
    /// Of the grid.
    pub column: usize,
    pub span: usize,
    pub is_last_row: bool,
    pub is_last_column: bool,
}

impl TableDesign {
    /// The format of a cell that sets `own` itself.
    pub fn cell(&self, own: TableFormat, place: Place) -> TableFormat {
        let outer = [
            place.row == 0,
            place.is_last_column,
            place.is_last_row,
            place.column == 0,
        ];
        let [top, right, bottom, left] = outer;
        let first_row = self.first_row && top;
        let last_row = self.last_row && bottom && !first_row;
        let first_column = self.first_column && left;
        let last_column = self.last_column && right && !first_column;
        // From the most general to the most specific, each with the sides that end the part.
        let mut parts: Vec<(&str, [bool; 4])> = Vec::new();
        let [rows, columns] = self.style.bands.map(|size| size.unwrap_or(1).max(1));
        if !self.no_columns && !first_column && !last_column {
            let i = place.column - usize::from(self.first_column);
            let name = ["band1Vert", "band2Vert"][i / columns % 2];
            let ends = (i + place.span).is_multiple_of(columns);
            let starts = i.is_multiple_of(columns);
            parts.push((name, [top, right || ends, bottom, left || starts]));
        }
        if !self.no_rows && !first_row && !last_row {
            let i = place.row - usize::from(self.first_row);
            let name = ["band1Horz", "band2Horz"][i / rows % 2];
            let ends = (i + 1).is_multiple_of(rows);
            let starts = i.is_multiple_of(rows);
            parts.push((name, [top || starts, right, bottom || ends, left]));
        }
        for (is_in, name) in [(first_row, "firstRow"), (last_row, "lastRow")] {
            if is_in {
                parts.push((name, [true, right, true, left]));
            }
        }
        for (is_in, name) in [(first_column, "firstCol"), (last_column, "lastCol")] {
            if is_in {
                parts.push((name, [top, true, bottom, true]));
            }
        }
        for (is_in, name) in [
            (first_row && first_column, "nwCell"),
            (first_row && last_column, "neCell"),
            (last_row && first_column, "swCell"),
            (last_row && last_column, "seCell"),
        ] {
            if is_in {
                parts.push((name, [true; 4]));
            }
        }
        let parts = parts.into_iter();
        let parts = parts.filter_map(|(name, outer)| Some((self.style.parts.get(name)?, outer)));
        parts
            .fold(self.style.whole.sides(outer), |all, (part, outer)| {
                all.with(part.sides(outer))
            })
            .with(self.own.sides(outer))
            .with(own)
    }
}

impl TableFormat {
    /// Reads `tblPr` or `tcPr`.
    // shortcut: every line is drawn solid, draw double and dashed ones when a document needs it
    pub fn read(xml: &str, w: &str, properties: &Element) -> Result<Self, DocxError> {
        let find = |lists: [&str; 2], names: &[&str]| {
            let mut lists = lists.iter();
            let list = lists.find_map(|l| properties.child(&format!("{w}{l}")))?;
            names.iter().find_map(|n| list.child(&format!("{w}{n}")))
        };
        let border = |names: &[&str]| -> Result<Option<Option<Border>>, DocxError> {
            let Some(e) = find(["tblBorders", "tcBorders"], names) else {
                return Ok(None);
            };
            let value = |name: &str| e.attr(xml, &format!("{w}{name}"));
            if matches!(value("val")?.as_deref(), None | Some("nil" | "none")) {
                return Ok(Some(None));
            }
            // In 1/8 pt, and Word draws 1/4 to 12 pt.
            let eighths = value("sz")?.and_then(|v| v.parse::<u32>().ok());
            Ok(Some(Some(Border {
                width: eighths.unwrap_or(4).clamp(2, 96) * 25 / 2,
                color: value("color")?.and_then(|c| hex(&c)).unwrap_or(0),
            })))
        };
        let margin = |names: &[&str]| -> Result<Option<u32>, DocxError> {
            let Some(e) = find(["tblCellMar", "tcMar"], names) else {
                return Ok(None);
            };
            let width = e.attr(xml, &format!("{w}w"))?;
            Ok(width
                .and_then(|v| v.parse::<u32>().ok())
                .map(|v| v.min(31680)))
        };
        let fill = match properties.child(&format!("{w}shd")) {
            Some(e) => Some(e.attr(xml, &format!("{w}fill"))?.and_then(|c| hex(&c))),
            None => None,
        };
        Ok(Self {
            borders: [
                border(&["top"])?,
                border(&["right", "end"])?,
                border(&["bottom"])?,
                border(&["left", "start"])?,
                border(&["insideH"])?,
                border(&["insideV"])?,
            ],
            margins: [
                margin(&["top"])?,
                margin(&["right", "end"])?,
                margin(&["bottom"])?,
                margin(&["left", "start"])?,
            ],
            fill,
            align: match properties.child(&format!("{w}vAlign")) {
                Some(e) => Some(match e.attr(xml, &format!("{w}val"))?.as_deref() {
                    Some("center") => CellAlign::Center,
                    Some("bottom") => CellAlign::Bottom,
                    _ => CellAlign::Top,
                }),
                None => None,
            },
            ..Self::default()
        })
    }

    pub fn with(self, over: Self) -> Self {
        Self {
            borders: std::array::from_fn(|i| over.borders[i].or(self.borders[i])),
            margins: std::array::from_fn(|i| over.margins[i].or(self.margins[i])),
            fill: over.fill.or(self.fill),
            align: over.align.or(self.align),
            layout: self.layout.with(over.layout),
            text: self.text.with(over.text),
        }
    }

    /// What this says about a cell. `outer` tells which of its sides, from the top clockwise, end
    /// the part of the table this is for.
    fn sides(&self, outer: [bool; 4]) -> Self {
        let side = |i: usize| self.borders[if outer[i] { i } else { 4 + i % 2 }];
        Self {
            borders: [side(0), side(1), side(2), side(3), None, None],
            ..self.clone()
        }
    }

    /// What a cell with this format shows.
    pub fn shown(&self) -> (CellBorders, CellMargins, Option<u32>) {
        let border = |side: usize| self.borders[side].flatten();
        let margin = |side: usize| self.margins[side];
        let usual = CellMargins::default();
        (
            CellBorders {
                top: border(0),
                right: border(1),
                bottom: border(2),
                left: border(3),
            },
            CellMargins {
                top: margin(0).unwrap_or(usual.top),
                right: margin(1).unwrap_or(usual.right),
                bottom: margin(2).unwrap_or(usual.bottom),
                left: margin(3).unwrap_or(usual.left),
            },
            self.fill.flatten(),
        )
    }
}

/// A color as `RRGGBB`, not `auto`.
fn hex(value: &str) -> Option<u32> {
    let is_hex = value.len() == 6 && value.bytes().all(|b| b.is_ascii_hexdigit());
    u32::from_str_radix(value, 16).ok().filter(|_| is_hex)
}

/// The fonts that `rFonts` can name through the theme.
#[derive(Clone, Default)]
pub struct Theme {
    major: ThemeFonts,
    minor: ThemeFonts,
}

#[derive(Clone, Default)]
struct ThemeFonts {
    latin: Option<Arc<str>>,
    east_asian: Option<Arc<str>>,
}

impl Theme {
    pub fn read(xml: &str) -> Result<Self, DocxError> {
        let root = xml::parse(xml)?;
        let a = split(root.name).0;
        let name = |local: &str| format!("{a}{local}");
        let scheme = root
            .child(&name("themeElements"))
            .and_then(|e| e.child(&name("fontScheme")));
        let fonts = |kind: &str| -> Result<ThemeFonts, DocxError> {
            let Some(fonts) = scheme.and_then(|e| e.child(&name(kind))) else {
                return Ok(ThemeFonts::default());
            };
            let typeface = |e: Option<&Element>| -> Result<Option<Arc<str>>, DocxError> {
                let value = e.map(|e| e.attr(xml, "typeface")).transpose()?.flatten();
                Ok(value.filter(|v| !v.is_empty()).map(Arc::from))
            };
            // shortcut: an open East Asian font is taken to be Korean, read `themeFontLang` when Chinese or Japanese documents are supported
            let mut korean = None;
            for e in fonts.children.iter().filter(|e| e.name == name("font")) {
                if e.attr(xml, "script")?.as_deref() == Some("Hang") {
                    korean = typeface(Some(e))?;
                }
            }
            Ok(ThemeFonts {
                latin: typeface(fonts.child(&name("latin")))?,
                east_asian: typeface(fonts.child(&name("ea")))?.or(korean),
            })
        };
        Ok(Self {
            major: fonts("majorFont")?,
            minor: fonts("minorFont")?,
        })
    }

    fn font(&self, name: &str) -> Option<Arc<str>> {
        let (fonts, script) = match name.strip_prefix("major") {
            Some(script) => (&self.major, script),
            None => (&self.minor, name.strip_prefix("minor")?),
        };
        match script {
            "Ascii" | "HAnsi" => fonts.latin.clone(),
            "EastAsia" => fonts.east_asian.clone(),
            _ => None,
        }
    }
}

struct Style {
    based_on: Option<String>,
    format: CharFormat,
    layout: ParagraphFormat,
    list: ListPlace,
    table: TableStyle,
}

impl StyleSheet {
    /// For a document without styles.
    pub fn new(theme: Theme) -> Self {
        Self {
            theme,
            ..Self::default()
        }
    }

    /// The base for text of a paragraph with this style where a table sets `table`: it wins over
    /// the document defaults, but not over the paragraph style.
    pub fn in_table(&self, style: Option<&str>, table: CharFormat) -> CharFormat {
        let own = self.own_formats.get(style.unwrap_or(""));
        let own = own.cloned().unwrap_or_default();
        self.defaults.clone().with(table).with(own)
    }

    pub fn table(
        &self,
        xml: &str,
        w: &str,
        properties: &Element,
    ) -> Result<TableDesign, DocxError> {
        let style = match properties.child(&format!("{w}tblStyle")) {
            Some(e) => e.attr(xml, &format!("{w}val"))?,
            None => None,
        };
        let style = style.and_then(|id| self.tables.get(&id));
        let style = style.unwrap_or(&self.default_table).clone();
        let look = properties.child(&format!("{w}tblLook"));
        let value = |name: &str| -> Result<Option<String>, DocxError> {
            let value = look.map(|e| e.attr(xml, &format!("{w}{name}")));
            Ok(value.transpose()?.flatten())
        };
        let bits = value("val")?.and_then(|v| u32::from_str_radix(&v, 16).ok());
        let is_set = |name: &str, bit: u32| -> Result<bool, DocxError> {
            Ok(match value(name)? {
                Some(v) => is_on(&v),
                None => bits.unwrap_or(0) & bit != 0,
            })
        };
        Ok(TableDesign {
            style,
            own: TableFormat::read(xml, w, properties)?,
            first_row: is_set("firstRow", 0x20)?,
            last_row: is_set("lastRow", 0x40)?,
            first_column: is_set("firstColumn", 0x80)?,
            last_column: is_set("lastColumn", 0x100)?,
            no_rows: is_set("noHBand", 0x200)?,
            no_columns: is_set("noVBand", 0x400)?,
        })
    }

    pub fn read(xml: &str, theme: Theme, numbering: &Numbering) -> Result<Self, DocxError> {
        let root = xml::parse(xml)?;
        let w = split(root.name).0;
        let name = |local: &str| format!("{w}{local}");
        let defaults = root
            .child(&name("docDefaults"))
            .and_then(|e| e.child(&name("rPrDefault")))
            .and_then(|e| e.child(&name("rPr")))
            .map(|e| char_format(xml, w, e, &theme))
            .transpose()?
            .unwrap_or_default();
        let default_layout = root
            .child(&name("docDefaults"))
            .and_then(|e| e.child(&name("pPrDefault")))
            .and_then(|e| e.child(&name("pPr")))
            .map(|e| paragraph_format(xml, w, e))
            .transpose()?
            .unwrap_or_default();

        let mut paragraphs = BTreeMap::new();
        let mut characters = BTreeMap::new();
        let mut tables = BTreeMap::new();
        let mut default_id = None;
        let mut default_table = None;
        for element in root.children.iter().filter(|e| e.name == name("style")) {
            let Some(id) = element.attr(xml, &name("styleId"))? else {
                continue;
            };
            let is_default = element.attr(xml, &name("default"))?;
            let is_default = is_on(is_default.as_deref().unwrap_or("0"));
            let styles = match element.attr(xml, &name("type"))?.as_deref() {
                Some("character") => &mut characters,
                None | Some("paragraph") => {
                    if is_default {
                        default_id = Some(id.clone());
                    }
                    &mut paragraphs
                }
                Some("table") => {
                    if is_default {
                        default_table = Some(id.clone());
                    }
                    &mut tables
                }
                _ => continue,
            };
            let based_on = match element.child(&name("basedOn")) {
                Some(e) => e.attr(xml, &name("val"))?,
                None => None,
            };
            let format = match element.child(&name("rPr")) {
                Some(e) => char_format(xml, w, e, &theme)?,
                None => CharFormat::default(),
            };
            let layout = match element.child(&name("pPr")) {
                Some(e) => paragraph_format(xml, w, e)?,
                None => ParagraphFormat::default(),
            };
            let list = match element.child(&name("pPr")) {
                Some(e) => numbering.of_style(&id, ListPlace::read(xml, w, e)?),
                None => ListPlace::default(),
            };
            let read_table = |element: &Element| -> Result<TableFormat, DocxError> {
                let mut table = TableFormat::default();
                for part in ["tblPr", "tcPr"] {
                    if let Some(e) = element.child(&name(part)) {
                        table = table.with(TableFormat::read(xml, w, e)?);
                    }
                }
                if let Some(e) = element.child(&name("pPr")) {
                    table.layout = paragraph_format(xml, w, e)?;
                }
                if let Some(e) = element.child(&name("rPr")) {
                    table.text = char_format(xml, w, e, &theme)?;
                }
                Ok(table)
            };
            let mut table = TableStyle {
                whole: read_table(element)?,
                ..TableStyle::default()
            };
            for part in element
                .children
                .iter()
                .filter(|e| e.name == name("tblStylePr"))
            {
                let format = read_table(part)?;
                match part.attr(xml, &name("type"))?.as_deref() {
                    Some("wholeTable") => table.whole = table.whole.with(format),
                    Some(kind) => {
                        table.parts.insert(kind.to_owned(), format);
                    }
                    None => {}
                }
            }
            if let Some(properties) = element.child(&name("tblPr")) {
                for (i, size) in ["tblStyleRowBandSize", "tblStyleColBandSize"]
                    .iter()
                    .enumerate()
                {
                    if let Some(e) = properties.child(&name(size)) {
                        table.bands[i] = e.attr(xml, &name("val"))?.and_then(|v| v.parse().ok());
                    }
                }
            }
            let style = Style {
                based_on,
                format,
                layout,
                list,
                table,
            };
            styles.insert(id, style);
        }
        let layouts = |base: ParagraphFormat| -> BTreeMap<_, _> {
            let layouts = paragraphs.keys().map(|id| {
                let mut place = ListPlace::default();
                let layout = chain(&paragraphs, id)
                    .into_iter()
                    .fold(base.clone(), |all, s| {
                        place = place.with(s.list);
                        // A style wins over the list it names, but not over one named further down.
                        let list = s.list.is_set().then_some(place);
                        let level = list.and_then(|place| numbering.level(place));
                        let list = level.map(|(_, l)| l.layout.clone()).unwrap_or_default();
                        all.with(list).with(s.layout.clone())
                    });
                (id.clone(), layout)
            });
            layouts.collect()
        };
        let mut list_places: BTreeMap<_, _> = paragraphs
            .keys()
            .map(|id| {
                let chain = chain(&paragraphs, id).into_iter().map(|s| s.list);
                (
                    id.clone(),
                    chain.fold(ListPlace::default(), ListPlace::with),
                )
            })
            .collect();
        if let Some(own) = default_id.as_ref().and_then(|id| list_places.get(id)) {
            list_places.insert(String::new(), *own);
        }
        let mut own_layouts = layouts(ParagraphFormat::default());
        let layouts = layouts(default_layout.clone());
        // Paragraphs that name no style have the default one.
        if let Some(own) = default_id.as_ref().and_then(|id| own_layouts.get(id)) {
            own_layouts.insert(String::new(), own.clone());
        }
        let tables: BTreeMap<_, _> = tables
            .keys()
            .map(|id| {
                let chain = chain(&tables, id).into_iter().map(|s| s.table.clone());
                (
                    id.clone(),
                    chain.fold(TableStyle::default(), TableStyle::with),
                )
            })
            .collect();
        let resolved = |styles: &BTreeMap<String, Style>, base: CharFormat| {
            let formats = styles.keys().map(|id| {
                let chain = chain(styles, id).into_iter().map(|s| s.format.clone());
                (id.clone(), chain.fold(base.clone(), CharFormat::with))
            });
            formats.collect::<BTreeMap<_, _>>()
        };
        let mut own_formats = resolved(&paragraphs, CharFormat::default());
        if let Some(own) = default_id.as_ref().and_then(|id| own_formats.get(id)) {
            own_formats.insert(String::new(), own.clone());
        }
        let paragraphs = resolved(&paragraphs, defaults.clone());
        Ok(Self {
            styles: Styles {
                default_layout: default_id
                    .as_ref()
                    .and_then(|id| layouts.get(id).cloned())
                    .unwrap_or(default_layout),
                layouts,
                default: default_id
                    .and_then(|id| paragraphs.get(&id).cloned())
                    .unwrap_or_else(|| defaults.clone()),
                paragraphs,
                ..Styles::default()
            },
            characters: resolved(&characters, CharFormat::default()),
            own_layouts,
            list_places,
            own_formats,
            defaults,
            default_table: default_table
                .and_then(|id| tables.get(&id).cloned())
                .unwrap_or_default(),
            tables,
            theme,
            running: BTreeMap::new(),
            has_even: false,
        })
    }

    /// The format of a run: its character style and what it sets itself.
    // shortcut: bold in both a paragraph and a character style stays bold where Word turns it off, combine them when a document shows it
    pub fn run(&self, xml: &str, w: &str, properties: &Element) -> Result<CharFormat, DocxError> {
        let style = match properties.child(&format!("{w}rStyle")) {
            Some(e) => e.attr(xml, &format!("{w}val"))?,
            None => None,
        };
        let style = style.and_then(|id| self.characters.get(&id).cloned());
        Ok(style
            .unwrap_or_default()
            .with(char_format(xml, w, properties, &self.theme)?))
    }
}

/// The style and those it is based on, the most general first.
fn chain<'a>(styles: &'a BTreeMap<String, Style>, id: &'a str) -> Vec<&'a Style> {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut next = Some(id);
    // A broken file can have styles that are based on each other.
    while let Some(id) = next.filter(|id| seen.insert(*id)) {
        let Some(style) = styles.get(id) else { break };
        chain.push(style);
        next = style.based_on.as_deref();
    }
    chain.reverse();
    chain
}

pub fn paragraph_format(
    xml: &str,
    w: &str,
    properties: &Element,
) -> Result<ParagraphFormat, DocxError> {
    let value = |element: &str, names: &[&str]| -> Result<Option<String>, DocxError> {
        let Some(e) = properties.child(&format!("{w}{element}")) else {
            return Ok(None);
        };
        for name in names {
            if let Some(value) = e.attr(xml, &format!("{w}{name}"))? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    };
    // At most the 22 inches Word allows. Text is not moved out into the margin.
    let twips = |value: Option<String>| {
        let value = value.and_then(|v| v.parse::<i32>().ok());
        value.map(|v| v.clamp(0, 31680) as u32)
    };
    let hanging = twips(value("ind", &["hanging"])?);
    let first_line = match hanging {
        Some(v) => Some(-(v as i32)),
        None => twips(value("ind", &["firstLine"])?).map(|v| v as i32),
    };
    let rule = value("spacing", &["lineRule"])?;
    let line = twips(value("spacing", &["line"])?).filter(|v| *v > 0);
    let on = |name: &str| -> Result<Option<bool>, DocxError> {
        let Some(e) = properties.child(&format!("{w}{name}")) else {
            return Ok(None);
        };
        let value = e.attr(xml, &format!("{w}val"))?;
        Ok(Some(is_on(value.as_deref().unwrap_or("1"))))
    };
    Ok(ParagraphFormat {
        tabs: tab_stops(xml, w, properties)?,
        align: value("jc", &["val"])?.map(|v| match v.as_str() {
            "center" => Align::Center,
            "right" | "end" => Align::Right,
            "both" | "distribute" => Align::Justify,
            _ => Align::Left,
        }),
        space_before: twips(value("spacing", &["before"])?),
        space_after: twips(value("spacing", &["after"])?),
        indent_left: twips(value("ind", &["left", "start"])?),
        indent_right: twips(value("ind", &["right", "end"])?),
        first_line,
        line_spacing: line.map(|v| match rule.as_deref() {
            Some("exact") => LineSpacing::Exactly(v),
            Some("atLeast") => LineSpacing::AtLeast(v),
            _ => LineSpacing::Multiple(v),
        }),
        keep_next: on("keepNext")?,
        keep_lines: on("keepLines")?,
        page_break_before: on("pageBreakBefore")?,
        widow_control: on("widowControl")?,
        // shortcut: `wordWrap` is not read, use it when it is known what Word does with Korean text
        break_words: None,
    })
}

fn tab_stops(xml: &str, w: &str, properties: &Element) -> Result<Vec<TabStop>, DocxError> {
    let mut stops: Vec<TabStop> = Vec::new();
    let list = properties.child(&format!("{w}tabs"));
    // At most the 64 stops Word allows.
    for e in list.map_or(&[][..], |l| &l.children).iter().take(64) {
        let value = |name: &str| e.attr(xml, &format!("{w}{name}"));
        let Some(at) = value("pos")?.and_then(|v| v.parse::<i32>().ok()) else {
            continue;
        };
        let align = match value("val")?.as_deref() {
            Some("clear") => TabAlign::Clear,
            Some("center") => TabAlign::Center,
            Some("right" | "end") => TabAlign::Right,
            Some("decimal") => TabAlign::Decimal,
            // shortcut: the line of a `bar` is not drawn, add it when a document uses it
            Some("bar") => continue,
            _ => TabAlign::Left,
        };
        let leader = match value("leader")?.as_deref() {
            Some("dot") => Some('.'),
            Some("hyphen") => Some('-'),
            Some("underscore" | "heavy") => Some('_'),
            Some("middleDot") => Some('·'),
            _ => None,
        };
        let at = at.clamp(-31680, 31680);
        stops.retain(|stop| stop.at != at);
        stops.push(TabStop { at, align, leader });
    }
    stops.sort_by_key(|stop| stop.at);
    Ok(stops)
}

/// Page setup from a `sectPr` element.
// shortcut: text columns and even or odd page starts are not read, add them when pages show them
pub fn section(xml: &str, w: &str, properties: &Element) -> Result<model::Section, DocxError> {
    let value = |element: &str, name: &str| -> Result<Option<String>, DocxError> {
        match properties.child(&format!("{w}{element}")) {
            Some(e) => Ok(e.attr(xml, &format!("{w}{name}"))?),
            None => Ok(None),
        }
    };
    // At most the 22 inches Word allows. A negative margin only means that headers may overlap it.
    let twips = |element: &str, name: &str, default: u32| -> Result<u32, DocxError> {
        let value = value(element, name)?.and_then(|v| v.parse::<i32>().ok());
        Ok(value.map_or(default, |v| v.unsigned_abs().min(31680)))
    };
    let overlaps = |name: &str| -> Result<bool, DocxError> {
        Ok(value("pgMar", name)?.is_some_and(|v| v.starts_with('-')))
    };
    let default = model::Section::default();
    Ok(model::Section {
        width: twips("pgSz", "w", default.width)?,
        height: twips("pgSz", "h", default.height)?,
        top: twips("pgMar", "top", default.top)?,
        right: twips("pgMar", "right", default.right)?,
        bottom: twips("pgMar", "bottom", default.bottom)?,
        left: twips("pgMar", "left", default.left)?,
        continuous: value("type", "val")?.as_deref() == Some("continuous"),
        header: twips("pgMar", "header", default.header)?,
        footer: twips("pgMar", "footer", default.footer)?,
        overlaps: [overlaps("top")?, overlaps("bottom")?],
        has_first: match properties.child(&format!("{w}titlePg")) {
            Some(e) => is_on(e.attr(xml, &format!("{w}val"))?.as_deref().unwrap_or("1")),
            None => false,
        },
        first_number: value("pgNumType", "start")?.and_then(|v| v.parse().ok()),
        numbers: number_style(value("pgNumType", "fmt")?.as_deref()),
        ..default
    })
}

/// The paragraph properties `source`, which may be empty, with `changes` written into them.
// shortcut: left and right are swapped in right-to-left paragraphs, read `bidi` when those are laid out
// shortcut: indents a style gives in characters (`leftChars`) still win in Word, read them when that shows up
pub fn paragraph_properties(
    w: &str,
    source: &str,
    changes: ParagraphFormat,
) -> Result<String, DocxError> {
    let mut spacing = Attributes::default();
    let mut indent = Attributes::default();
    let mut align = Attributes::default();
    if let Some(v) = changes.space_before {
        spacing.drop(&["before", "beforeLines", "beforeAutospacing"]);
        spacing.set("before", v);
    }
    if let Some(v) = changes.space_after {
        spacing.drop(&["after", "afterLines", "afterAutospacing"]);
        spacing.set("after", v);
    }
    if let Some(v) = changes.line_spacing {
        let (line, rule) = match v {
            LineSpacing::Multiple(v) => (v, "auto"),
            LineSpacing::AtLeast(v) => (v, "atLeast"),
            LineSpacing::Exactly(v) => (v, "exact"),
        };
        spacing.drop(&["line", "lineRule"]);
        spacing.set("line", line);
        spacing.set("lineRule", rule);
    }
    if let Some(v) = changes.indent_left {
        indent.drop(&["left", "start", "leftChars", "startChars"]);
        indent.set("left", v);
    }
    if let Some(v) = changes.indent_right {
        indent.drop(&["right", "end", "rightChars", "endChars"]);
        indent.set("right", v);
    }
    if let Some(v) = changes.first_line {
        indent.drop(&["firstLine", "hanging", "firstLineChars", "hangingChars"]);
        let name = if v < 0 { "hanging" } else { "firstLine" };
        indent.set(name, v.unsigned_abs());
    }
    if let Some(v) = changes.align {
        let value = match v {
            Align::Left => "left",
            Align::Center => "center",
            Align::Right => "right",
            Align::Justify => "both",
        };
        align.drop(&["val"]);
        align.set("val", value);
    }
    let mut out = source.to_owned();
    for (name, attributes) in [("spacing", spacing), ("ind", indent), ("jc", align)] {
        if !attributes.new.is_empty() {
            out = with_attributes(w, &out, name, &attributes)?;
        }
    }
    Ok(out)
}

/// Changes to the attributes of one element.
#[derive(Default)]
struct Attributes {
    dropped: Vec<&'static str>,
    new: Vec<(&'static str, String)>,
}

impl Attributes {
    fn drop(&mut self, names: &[&'static str]) {
        self.dropped.extend(names);
    }

    fn set(&mut self, name: &'static str, value: impl ToString) {
        self.new.push((name, value.to_string()));
    }
}

/// The paragraph properties `source` with changed attributes in the child `name`, which is added
/// when it is missing.
fn with_attributes(
    w: &str,
    source: &str,
    name: &str,
    changes: &Attributes,
) -> Result<String, DocxError> {
    // The end of the order the schema requires.
    const ORDER: [&str; 15] = [
        "spacing",
        "ind",
        "contextualSpacing",
        "mirrorIndents",
        "suppressOverlap",
        "jc",
        "textDirection",
        "textAlignment",
        "textboxTightWrap",
        "outlineLvl",
        "divId",
        "cnfStyle",
        "rPr",
        "sectPr",
        "pPrChange",
    ];
    let old = match source {
        "" => None,
        _ => Some(xml::parse(source)?).filter(|e| !e.children.is_empty()),
    };
    let element = old.as_ref().and_then(|e| e.child(&format!("{w}{name}")));
    let new = changed_element(w, source, name, element, changes);
    let Some(old) = &old else {
        return Ok(format!("<{w}pPr>{new}</{w}pPr>"));
    };
    let place = match element {
        Some(element) => element.span.clone(),
        None => {
            let after = ORDER.iter().skip_while(|n| **n != name).skip(1);
            let after: Vec<&str> = after.copied().collect();
            let is_after =
                |e: &&Element| e.name.strip_prefix(w).is_some_and(|n| after.contains(&n));
            let next = old.children.iter().find(is_after);
            let at = next.map_or(old.content.end, |e| e.span.start);
            at..at
        }
    };
    let mut out = source.to_owned();
    out.replace_range(place, &new);
    Ok(out)
}

/// The empty element `name` with the attributes of `element` in `source` and the changes to them.
fn changed_element(
    w: &str,
    source: &str,
    name: &str,
    element: Option<&Element>,
    changes: &Attributes,
) -> String {
    let mut new = format!("<{w}{name}");
    if let Some(element) = element {
        let tag = &source[element.span.start + 1 + element.name.len()..element.content.start];
        for (key, attribute) in raw_attributes(tag) {
            let local = key.strip_prefix(w).unwrap_or("");
            if !changes.dropped.contains(&local) {
                new.push(' ');
                new.push_str(attribute);
            }
        }
    }
    for (key, value) in &changes.new {
        new.push_str(&format!(" {w}{key}=\"{value}\""));
    }
    new.push_str("/>");
    new
}

/// Names of the attributes in a well-formed tag, each with the attribute as written.
fn raw_attributes(mut tag: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    loop {
        tag = tag.trim_start();
        let Some(equals) = tag.find('=') else { break };
        let Some(open) = tag.find(['"', '\'']) else {
            break;
        };
        let quote = &tag[open..=open];
        let Some(length) = tag[open + 1..].find(quote) else {
            break;
        };
        let end = open + 1 + length + 1;
        out.push((tag[..equals].trim_end(), &tag[..end]));
        tag = &tag[end..];
    }
    out
}

pub fn is_on(value: &str) -> bool {
    !matches!(value, "0" | "false" | "off" | "none")
}

pub fn char_format(
    xml: &str,
    w: &str,
    properties: &Element,
    theme: &Theme,
) -> Result<CharFormat, DocxError> {
    let mut format = CharFormat::default();
    if let Some(e) = properties.child(&format!("{w}rFonts")) {
        // In one element the theme wins over a name.
        let font = |name: &str| -> Result<Option<Arc<str>>, DocxError> {
            let themed = e.attr(xml, &format!("{w}{name}Theme"))?;
            if let Some(font) = themed.and_then(|name| theme.font(&name)) {
                return Ok(Some(font));
            }
            let named = e.attr(xml, &format!("{w}{name}"))?;
            Ok(named.filter(|v| !v.is_empty()).map(Arc::from))
        };
        format.latin_font = match font("ascii")? {
            Some(font) => Some(font),
            None => font("hAnsi")?,
        };
        format.east_asian_font = font("eastAsia")?;
    }
    for e in &properties.children {
        let Some(local) = e.name.strip_prefix(w) else {
            continue;
        };
        if !matches!(
            local,
            "b" | "i" | "u" | "strike" | "dstrike" | "color" | "spacing" | "w" | "sz" | "vertAlign"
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
            "spacing" => format.letter_spacing = value.and_then(|v| v.parse().ok()),
            "vertAlign" => {
                format.script = match value.as_deref() {
                    Some("superscript") => Some(Script::Super),
                    Some("subscript") => Some(Script::Sub),
                    Some("baseline") => Some(Script::Normal),
                    _ => None,
                };
            }
            "w" => {
                format.stretch = value.and_then(|v| v.trim_end_matches('%').parse().ok());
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
/// `inherited` is what the text looks like without them, or `None` when that is not known.
pub fn run_properties(
    w: &str,
    source: &str,
    changes: &CharFormat,
    inherited: Option<&CharFormat>,
) -> Result<String, DocxError> {
    if *changes == CharFormat::default() {
        return Ok(source.to_owned());
    }
    let old = match source {
        "" => Vec::new(),
        _ => xml::parse(source)?.children,
    };
    // shortcut: any character style counts as unknown, look it up when its explicit "off" causes trouble
    let has_style = old.iter().any(|e| e.name.strip_prefix(w) == Some("rStyle"));
    let inherited = inherited.filter(|_| !has_style);
    // Some readers take an explicit "off" for "on", so it is left out where nothing turns it on.
    let is_needed = |on: bool, base: fn(&CharFormat) -> Option<bool>| {
        on || inherited.is_none_or(|f| base(f) == Some(true))
    };
    let element = |name, value: String| (name, format!("<{w}{name} {w}val=\"{value}\"/>"));
    let switch = |name, on: Option<bool>, base: fn(&CharFormat) -> Option<bool>| {
        on.map(|on| match is_needed(on, base) {
            true => element(name, u8::from(on).to_string()),
            false => (name, String::new()),
        })
    };
    let underline = |on| if on { "single" } else { "none" };
    let mut fonts = Attributes::default();
    if let Some(font) = &changes.latin_font {
        fonts.drop(&["ascii", "asciiTheme", "hAnsi", "hAnsiTheme"]);
        fonts.set("ascii", escape(&**font));
        fonts.set("hAnsi", escape(&**font));
    }
    if let Some(font) = &changes.east_asian_font {
        fonts.drop(&["eastAsia", "eastAsiaTheme"]);
        fonts.set("eastAsia", escape(&**font));
    }
    let fonts = (!fonts.new.is_empty()).then(|| {
        let element = old
            .iter()
            .find(|e| e.name.strip_prefix(w) == Some("rFonts"));
        let new = changed_element(w, source, "rFonts", element, &fonts);
        ("rFonts", new)
    });
    let new: Vec<(&str, String)> = [
        fonts,
        switch("b", changes.bold, |f| f.bold),
        switch("i", changes.italic, |f| f.italic),
        switch("strike", changes.strike, |f| f.strike),
        changes.color.map(|c| element("color", format!("{c:06X}"))),
        changes.half_points.map(|v| element("sz", v.to_string())),
        changes
            .underline
            .map(|on| match is_needed(on, |f| f.underline) {
                true => element("u", underline(on).into()),
                false => ("u", String::new()),
            }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let rank = |name: &str| match name.strip_prefix(w).unwrap_or(name) {
        "rPrChange" => ORDER.len() + 1,
        local => ORDER
            .iter()
            .position(|o| *o == local)
            .unwrap_or(ORDER.len()),
    };
    let mut all: Vec<(usize, &str)> = Vec::new();
    for child in old {
        let local = child.name.strip_prefix(w).unwrap_or("");
        let replaced = new.iter().any(|(name, _)| *name == local)
            || local == "dstrike" && changes.strike.is_some();
        if !replaced {
            all.push((rank(child.name), &source[child.span]));
        }
    }
    all.extend(
        new.iter()
            .map(|(name, xml)| (rank(&format!("{w}{name}")), xml.as_str())),
    );
    all.sort_by_key(|(rank, _)| *rank);
    let children: String = all.into_iter().map(|(_, xml)| xml).collect();
    if children.is_empty() {
        return Ok(children);
    }
    Ok(format!("<{w}rPr>{children}</{w}rPr>"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_superscripts() {
        let read = |value: &str| {
            let xml = format!(r#"<w:rPr><w:vertAlign w:val="{value}"/></w:rPr>"#);
            let root = xml::parse(&xml).unwrap();
            let format = char_format(&xml, "w:", &root, &Theme::default());
            format.unwrap().script
        };
        assert_eq!(read("superscript"), Some(Script::Super));
        assert_eq!(read("subscript"), Some(Script::Sub));
        // Turns off what the style says.
        assert_eq!(read("baseline"), Some(Script::Normal));
        assert_eq!(read("x"), None);
    }

    #[test]
    fn reads_character_width_and_spacing() {
        let read = |properties: &str| {
            let xml = format!("<w:rPr>{properties}</w:rPr>");
            let root = xml::parse(&xml).unwrap();
            let format = char_format(&xml, "w:", &root, &Theme::default()).unwrap();
            (format.letter_spacing, format.stretch)
        };
        assert_eq!(
            read(r#"<w:spacing w:val="-10"/><w:w w:val="80"/>"#),
            (Some(-10), Some(80))
        );
        assert_eq!(read(r#"<w:w w:val="150%"/>"#), (None, Some(150)));
        assert_eq!(read(r#"<w:spacing w:val="x"/><w:w/>"#), (None, None));
    }
}
