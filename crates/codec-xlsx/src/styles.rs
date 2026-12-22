//! Reads how cells look: fonts, fills, number formats and alignment.

use std::{collections::HashMap, sync::Arc};

use model::{
    Align, CharFormat,
    grid::{CellStyle, Vertical},
};
use quick_xml::events::BytesStart;

use crate::{Result, Visitor, attributes, is_on};

/// Colors of the theme in the order in which cells refer to them.
const SLOTS: [&str; 12] = [
    "lt1", "dk1", "lt2", "dk2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6",
    "hlink", "folHlink",
];

/// Colors with the numbers 8 to 63. 0 to 7 are the same as 8 to 15.
// shortcut: a palette of the workbook's own is not read, use it when an old file shows wrong colors
const INDEXED: [u32; 56] = [
    0x000000, 0xffffff, 0xff0000, 0x00ff00, 0x0000ff, 0xffff00, 0xff00ff, 0x00ffff, 0x800000,
    0x008000, 0x000080, 0x808000, 0x800080, 0x008080, 0xc0c0c0, 0x808080, 0x9999ff, 0x993366,
    0xffffcc, 0xccffff, 0x660066, 0xff8080, 0x0066cc, 0xccccff, 0x000080, 0xff00ff, 0xffff00,
    0x00ffff, 0x800080, 0x800000, 0x008080, 0x0000ff, 0x00ccff, 0xccffff, 0xccffcc, 0xffff99,
    0x99ccff, 0xff99cc, 0xcc99ff, 0xffcc99, 0x3366ff, 0x33cccc, 0x99cc00, 0xffcc00, 0xff9900,
    0xff6600, 0x666699, 0x969696, 0x003366, 0x339966, 0x003300, 0x333300, 0x993300, 0x993366,
    0x333399, 0x333333,
];

/// Number formats that files refer to without giving them.
// shortcut: dates have the Korean order, choose by language when the app has a language setting
fn built_in(id: u32) -> &'static str {
    match id {
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        12 => "# ?/?",
        13 => "# ??/??",
        14 => "yyyy-mm-dd",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "yyyy-mm-dd h:mm",
        37 => "#,##0;-#,##0",
        38 => "#,##0;[Red]-#,##0",
        39 => "#,##0.00;-#,##0.00",
        40 => "#,##0.00;[Red]-#,##0.00",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mm:ss.0",
        48 => "##0.0E+0",
        49 => "@",
        _ => "",
    }
}

fn hex(value: &str) -> Option<u32> {
    // The first two of eight digits are the opacity, which cells do not have.
    let digits = value.get(value.len().checked_sub(6)?..)?;
    u32::from_str_radix(digits, 16).ok()
}

#[derive(Default)]
pub struct Theme {
    colors: [Option<u32>; SLOTS.len()],
    slot: Option<usize>,
}

impl Visitor for Theme {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        if let Some(slot) = SLOTS.iter().position(|s| *s == name) {
            self.slot = Some(slot);
        }
        let Some(slot) = self.slot else {
            return Ok(());
        };
        let wanted = match name {
            "srgbClr" => "val",
            "sysClr" => "lastClr",
            _ => return Ok(()),
        };
        attributes(element, |name, value| {
            if name == wanted {
                self.colors[slot] = hex(value);
            }
        })
    }

    fn end(&mut self, name: &str) -> Result<()> {
        if SLOTS.contains(&name) {
            self.slot = None;
        }
        Ok(())
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Section {
    #[default]
    Other,
    Fonts,
    Fills,
    Cells,
}

#[derive(Default)]
pub struct Styles {
    theme: Theme,
    section: Section,
    numbers: HashMap<u32, Arc<str>>,
    fonts: Vec<CharFormat>,
    fills: Vec<Option<u32>>,
    is_solid: bool,
    pub cells: Vec<CellStyle>,
}

impl Styles {
    pub fn new(theme: Theme) -> Self {
        Self {
            theme,
            ..Self::default()
        }
    }

    fn color(&self, element: &BytesStart) -> Result<Option<u32>> {
        let (mut color, mut tint) = (None, 0f64);
        attributes(element, |name, value| match name {
            "rgb" => color = hex(value),
            "theme" => {
                let slot = value.parse::<usize>().ok();
                color = slot.and_then(|i| *self.theme.colors.get(i)?);
            }
            "indexed" => {
                let i = value.parse::<usize>().ok();
                let i = i.map(|i| if i < 8 { i } else { i - 8 });
                color = i.and_then(|i| INDEXED.get(i).copied());
            }
            "tint" => tint = value.parse().unwrap_or(0.),
            _ => {}
        })?;
        Ok(color.map(|color| tinted(color, tint)))
    }

    fn font(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        if name == "font" {
            self.fonts.push(CharFormat::default());
            return Ok(());
        }
        let color = match name {
            "color" => self.color(element)?,
            _ => None,
        };
        let Some(font) = self.fonts.last_mut() else {
            return Ok(());
        };
        let mut val = None;
        attributes(element, |name, value| {
            if name == "val" {
                val = Some(value.to_owned());
            }
        })?;
        let on = Some(val.as_deref().is_none_or(is_on));
        match name {
            "b" => font.bold = on,
            "i" => font.italic = on,
            "strike" => font.strike = on,
            "u" => font.underline = Some(val.as_deref() != Some("none")),
            "color" => font.color = color,
            "sz" => {
                let points = val.and_then(|v| v.parse::<f64>().ok());
                let points = points.filter(|p| (1. ..=409.).contains(p));
                font.half_points = points.map(|p| (p * 2.).round() as u32);
            }
            "name" => {
                let name: Option<Arc<str>> = val.map(Into::into);
                font.latin_font = name.clone();
                font.east_asian_font = name;
            }
            _ => {}
        }
        Ok(())
    }

    fn cell(&mut self, element: &BytesStart) -> Result<()> {
        let mut style = CellStyle::default();
        attributes(element, |name, value| {
            let Ok(id) = value.parse::<u32>() else {
                return;
            };
            let i = id as usize;
            match name {
                "numFmtId" => {
                    let own = self.numbers.get(&id).cloned();
                    style.number = own.unwrap_or_else(|| built_in(id).into());
                }
                "fontId" => style.text = self.fonts.get(i).cloned().unwrap_or_default(),
                "fillId" => style.fill = self.fills.get(i).copied().flatten(),
                _ => {}
            }
        })?;
        self.cells.push(style);
        Ok(())
    }
}

/// Lighter for a positive `tint`, darker for a negative one.
fn tinted(color: u32, tint: f64) -> u32 {
    let tint = tint.clamp(-1., 1.);
    let part = |shift: u32| {
        let c = f64::from((color >> shift) & 0xff);
        let c = if tint < 0. {
            c * (1. + tint)
        } else {
            c + (255. - c) * tint
        };
        (c.round() as u32) << shift
    };
    part(16) | part(8) | part(0)
}

impl Visitor for Styles {
    fn start(&mut self, name: &str, element: &BytesStart) -> Result<()> {
        match name {
            "fonts" => self.section = Section::Fonts,
            "fills" => self.section = Section::Fills,
            "cellXfs" => self.section = Section::Cells,
            // Fonts and fills in here belong to conditions and not to cells.
            "borders" | "cellStyleXfs" | "cellStyles" | "dxfs" | "tableStyles" | "colors" => {
                self.section = Section::Other;
            }
            "numFmt" if self.section == Section::Other => {
                let (mut id, mut code) = (None, None);
                attributes(element, |name, value| match name {
                    "numFmtId" => id = value.parse().ok(),
                    "formatCode" => code = Some(Arc::from(value)),
                    _ => {}
                })?;
                if let (Some(id), Some(code)) = (id, code) {
                    self.numbers.entry(id).or_insert(code);
                }
            }
            _ if self.section == Section::Fonts => self.font(name, element)?,
            "fill" if self.section == Section::Fills => self.fills.push(None),
            // shortcut: patterns and gradients are left out, draw them when a workbook depends on them
            "patternFill" => attributes(element, |name, value| {
                if name == "patternType" {
                    self.is_solid = value == "solid";
                }
            })?,
            "fgColor" if self.section == Section::Fills && self.is_solid => {
                let color = self.color(element)?;
                if let Some(fill) = self.fills.last_mut() {
                    *fill = color;
                }
            }
            "xf" if self.section == Section::Cells => self.cell(element)?,
            "alignment" if self.section == Section::Cells => {
                let Some(style) = self.cells.last_mut() else {
                    return Ok(());
                };
                attributes(element, |name, value| match name {
                    "horizontal" => {
                        style.align = match value {
                            "left" => Some(Align::Left),
                            "center" | "centerContinuous" => Some(Align::Center),
                            "right" => Some(Align::Right),
                            "justify" | "distributed" => Some(Align::Justify),
                            _ => None,
                        }
                    }
                    "vertical" => {
                        style.vertical = match value {
                            "top" => Vertical::Top,
                            "center" => Vertical::Middle,
                            _ => Vertical::Bottom,
                        }
                    }
                    "wrapText" => style.wrap = is_on(value),
                    _ => {}
                })?;
            }
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self, name: &str) -> Result<()> {
        if name == "patternFill" {
            self.is_solid = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walk;

    #[test]
    fn cells_get_their_look() {
        let mut theme = Theme::default();
        let colors = r#"<a:theme><a:clrScheme><a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>
            <a:lt1><a:srgbClr val="FFFFFF"/></a:lt1><a:accent1><a:srgbClr val="406080"/></a:accent1>
            </a:clrScheme><a:fmtScheme><a:srgbClr val="123456"/></a:fmtScheme></a:theme>"#;
        walk(colors, &mut theme).unwrap();
        let mut styles = Styles::new(theme);
        let xml = r#"<styleSheet><numFmts><numFmt numFmtId="164" formatCode="0.0&quot;%&quot;"/></numFmts>
            <fonts><font><sz val="11"/><color theme="1"/><name val="맑은 고딕"/></font>
            <font><b/><i val="0"/><u/><sz val="10.5"/><color rgb="FFC00000"/></font></fonts>
            <fills><fill><patternFill patternType="none"/></fill>
            <fill><patternFill patternType="solid"><fgColor theme="4" tint="0.5"/><bgColor indexed="64"/></patternFill></fill></fills>
            <borders><border><left><color rgb="FF00FF00"/></left></border></borders>
            <cellStyleXfs><xf numFmtId="9"/></cellStyleXfs>
            <cellXfs><xf numFmtId="0" fontId="0" fillId="0"/>
            <xf numFmtId="164" fontId="1" fillId="1"><alignment horizontal="center" vertical="top" wrapText="1"/></xf>
            <xf numFmtId="3" fontId="9"/></cellXfs>
            <dxfs><dxf><font><b/></font><fill><patternFill patternType="solid"><fgColor rgb="FF111111"/></patternFill></fill></dxf></dxfs></styleSheet>"#;
        walk(xml, &mut styles).unwrap();
        let [plain, full, missing] = &styles.cells[..] else {
            panic!("{:?}", styles.cells);
        };
        assert_eq!(plain.text.latin_font.as_deref(), Some("맑은 고딕"));
        assert_eq!(
            (plain.text.half_points, plain.text.color),
            (Some(22), Some(0))
        );
        assert_eq!((plain.fill, &*plain.number, plain.align), (None, "", None));
        let text = &full.text;
        assert_eq!(
            (text.bold, text.italic, text.underline),
            (Some(true), Some(false), Some(true))
        );
        assert_eq!((text.half_points, text.color), (Some(21), Some(0xc00000)));
        assert_eq!((full.fill, &*full.number), (Some(0xa0b0c0), "0.0\"%\""));
        assert_eq!(
            (full.align, full.vertical, full.wrap),
            (Some(Align::Center), Vertical::Top, true)
        );
        assert_eq!(
            (&*missing.number, &missing.text),
            ("#,##0", &CharFormat::default())
        );
        assert_eq!((styles.fonts.len(), styles.fills.len()), (2, 2));
        assert_eq!(tinted(0x406080, -0.5), 0x203040);
    }
}
