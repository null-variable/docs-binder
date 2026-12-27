//! `BodyText`: paragraphs, tables, pictures and page setups, which become `section*.xml`.

use std::fmt::Write;

use crate::{
    HwpError, MAX_UNPACKED, NAMESPACES, XML,
    info::{NUMBERS, color, line, name},
    record::{Record, escaped, flag, i32_at, text_at, u8_at, u16_at, u32_at, units},
};

const PARAGRAPH: u32 = 50;
const TEXT: u32 = 51;
const FORMATS: u32 = 52;
const CONTROL: u32 = 55;
const LIST: u32 = 56;
const PAGE: u32 = 57;
const SHAPE: u32 = 60;
const TABLE: u32 = 61;
const PICTURE: u32 = 69;
const EQUATION: u32 = 72;

const COUNTED: [&str; 7] = [
    "PAGE",
    "FOOTNOTE",
    "ENDNOTE",
    "PICTURE",
    "TABLE",
    "EQUATION",
    "TOTAL_PAGE",
];

pub struct Converter {
    /// Ids of the files in the document, by the number that pictures use less one.
    images: Vec<Option<String>>,
    pub left_out: usize,
    /// Fields that have not ended yet, `None` for those left out.
    fields: Vec<Option<usize>>,
    next_field: usize,
}

/// Lists of paragraphs, such as cells. The paragraphs stand behind the record of their list.
fn lists<'r, 'a>(records: &'r [Record<'a>]) -> Vec<(&'r Record<'a>, &'r [Record<'a>])> {
    let lists = records.iter().enumerate().filter(|(_, r)| r.tag == LIST);
    let lists = lists.map(|(i, list)| {
        let rest = &records[i + 1..];
        let end = rest.iter().position(|r| r.tag != PARAGRAPH);
        (list, &rest[..end.unwrap_or(rest.len())])
    });
    lists.collect()
}

fn put(out: &mut String, text: std::fmt::Arguments) {
    // Writing to a string cannot fail.
    let _ = out.write_fmt(text);
}

fn control_id(data: &[u8]) -> [u8; 4] {
    u32_at(data, 0).to_be_bytes()
}

/// Size, place and margins that tables and pictures share.
fn placement(data: &[u8]) -> String {
    let flags = u32_at(data, 4);
    let width_from = ["PAPER", "PAGE", "COLUMN", "PARA", "ABSOLUTE"];
    let width_from = name(&width_from, flags >> 15 & 7);
    let height_from = name(&["PAPER", "PAGE", "ABSOLUTE"], flags >> 18 & 3);
    let vertical_from = name(&["PAPER", "PAGE", "PARA"], flags >> 3 & 3);
    let horizontal_from = name(&["PAPER", "PAGE", "COLUMN", "PARA"], flags >> 8 & 3);
    let vertical = ["TOP", "CENTER", "BOTTOM", "INSIDE", "OUTSIDE"];
    let vertical = name(&vertical, flags >> 5 & 7);
    let horizontal = ["LEFT", "CENTER", "RIGHT", "INSIDE", "OUTSIDE"];
    let horizontal = name(&horizontal, flags >> 10 & 7);
    let [inline, flows, overlaps, protect] = [0, 13, 14, 20].map(|bit| flag(flags, bit));
    let [y, x, width, height] = [8, 12, 16, 20].map(|at| u32_at(data, at));
    let margins = sides("outMargin", data, 28);
    format!(
        r#"<hp:sz width="{width}" widthRelTo="{width_from}" height="{height}" heightRelTo="{height_from}" protect="{protect}"/><hp:pos treatAsChar="{inline}" affectLSpacing="0" flowWithText="{flows}" allowOverlap="{overlaps}" holdAnchorAndSO="0" vertRelTo="{vertical_from}" horzRelTo="{horizontal_from}" vertAlign="{vertical}" horzAlign="{horizontal}" vertOffset="{y}" horzOffset="{x}"/>{margins}"#
    )
}

fn sides(name: &str, data: &[u8], at: usize) -> String {
    let [left, right, top, bottom] = [0, 2, 4, 6].map(|i| u16_at(data, at + i));
    format!(r#"<hp:{name} left="{left}" right="{right}" top="{top}" bottom="{bottom}"/>"#)
}

/// How text goes around an object.
fn wrap(data: &[u8]) -> String {
    let flags = u32_at(data, 4);
    // The published format lists six kinds, files have these four.
    let kinds = [
        "SQUARE",
        "TOP_AND_BOTTOM",
        "BEHIND_TEXT",
        "IN_FRONT_OF_TEXT",
    ];
    let kind = name(&kinds, flags >> 21 & 7);
    let flows = ["BOTH_SIDES", "LEFT_ONLY", "RIGHT_ONLY", "LARGEST_ONLY"];
    let flow = name(&flows, flags >> 24 & 3);
    let (id, order) = (u32_at(data, 36), u32_at(data, 24));
    format!(
        r#"id="{id}" zOrder="{order}" textWrap="{kind}" textFlow="{flow}" lock="0" dropcapstyle="None""#
    )
}

/// What a shape is filled with.
fn brush(data: &[u8], images: &[Option<String>]) -> String {
    let kinds = u32_at(data, 0);
    let (mut out, mut at) = (String::new(), 4);
    if kinds & 1 != 0 {
        let [face, hatch] = [4, 8].map(|at| color(u32_at(data, at)));
        put(
            &mut out,
            format_args!(r#"<hc:winBrush faceColor="{face}" hatchColor="{hatch}" alpha="0"/>"#),
        );
        at += 12;
    }
    if kinds & 4 != 0 {
        let kind = u32::from(u8_at(data, at)).saturating_sub(1);
        let kind = name(&["LINEAR", "RADIAL", "CONICAL", "SQUARE"], kind);
        let [angle, x, y, step] = [1, 5, 9, 13].map(|i| u32_at(data, at + i));
        let count = u32_at(data, at + 17) as usize;
        // More than two colors have their places in front.
        let skipped = if count > 2 { count } else { 0 };
        let colors_at = (at + 21).saturating_add(skipped.saturating_mul(4));
        let (colors, _) = data.get(colors_at..).unwrap_or_default().as_chunks::<4>();
        let colors = colors.iter().take(count);
        let colors: String = colors
            .map(|c| format!(r#"<hc:color value="{}"/>"#, color(u32::from_le_bytes(*c))))
            .collect();
        put(
            &mut out,
            format_args!(
                r#"<hc:gradation type="{kind}" angle="{angle}" centerX="{x}" centerY="{y}" step="{step}" colorNum="{count}" stepCenter="50" alpha="0">{colors}</hc:gradation>"#
            ),
        );
        at = colors_at.saturating_add(count.saturating_mul(4));
    }
    if kinds & 2 != 0 {
        let look = data.get(at..).unwrap_or_default();
        let number = usize::from(u16_at(look, 4)).checked_sub(1);
        if let Some(Some(image)) = number.and_then(|n| images.get(n)) {
            // shortcut: only a picture as large as the shape is told apart, name the others when the HWPX codec reads them
            let mode = if u8_at(look, 0) == 5 { "TOTAL" } else { "TILE" };
            put(
                &mut out,
                format_args!(
                    r#"<hc:imgBrush mode="{mode}"><hc:img binaryItemIDRef="{image}" bright="0" contrast="0" effect="REAL_PIC" alpha="0"/></hc:imgBrush>"#
                ),
            );
        }
    }
    if out.is_empty() {
        return out;
    }
    format!("<hc:fillBrush>{out}</hc:fillBrush>")
}

/// The shadow of a shape, which stands behind its filling.
fn shadow(data: &[u8]) -> String {
    let kinds = u32_at(data, 0);
    let mut at = 4usize;
    if kinds & 1 != 0 {
        at += 12;
    }
    if kinds & 4 != 0 {
        let count = u32_at(data, at + 17) as usize;
        let each = if count > 2 { 8 } else { 4 };
        at = at
            .saturating_add(21)
            .saturating_add(count.saturating_mul(each));
    }
    if kinds & 2 != 0 {
        at = at.saturating_add(6);
    }
    let rest = data.get(at..).unwrap_or_default();
    // More about the filling, and then how clear each kind of it is.
    let more = (u32_at(rest, 0) as usize).saturating_add(4 + (kinds & 7).count_ones() as usize);
    let rest = rest.get(more..).unwrap_or_default();
    let kinds = [
        "NONE",
        "PARELLEL_LEFTTOP",
        "PARELLEL_RIGHTTOP",
        "PARELLEL_LEFTBOTTOM",
        "PARELLEL_RIGHTBOTTOM",
    ];
    // shortcut: other kinds are left out, name them when the HWPX codec reads them
    let kind = name(&kinds, u32_at(rest, 0));
    if kind == "NONE" {
        return String::new();
    }
    let (ink, x, y) = (color(u32_at(rest, 4)), i32_at(rest, 8), i32_at(rest, 12));
    let clear = u8_at(rest, 21);
    format!(
        r#"<hp:shadow type="{kind}" color="{ink}" offsetX="{x}" offsetY="{y}" alpha="{clear}"/>"#
    )
}

/// How an object was moved, scaled and turned.
fn matrices(data: &[u8]) -> String {
    let matrix = |name: &str, at: usize| {
        let mut out = format!("<hc:{name}");
        for i in 0..6 {
            let at = at + i * 8;
            let bits = u64::from(u32_at(data, at)) | u64::from(u32_at(data, at + 4)) << 32;
            let value = Some(f64::from_bits(bits)).filter(|v| v.is_finite());
            put(
                &mut out,
                format_args!(r#" e{}="{}""#, i + 1, value.unwrap_or(0.)),
            );
        }
        out + "/>"
    };
    let pairs = data.get(96..).unwrap_or_default().len() / 96;
    let pairs = pairs.min(u16_at(data, 46).into());
    if pairs == 0 {
        return String::new();
    }
    let mut all = matrix("transMatrix", 48);
    for at in (0..pairs).map(|i| 96 + 96 * i) {
        all += &matrix("scaMatrix", at);
        all += &matrix("rotMatrix", at + 48);
    }
    format!("<hp:renderingInfo>{all}</hp:renderingInfo>")
}

// shortcut: columns of different widths become equal ones, write their widths when the layout has columns
fn columns(data: &[u8]) -> String {
    let flags = u16_at(data, 4);
    let kind = name(
        &["NEWSPAPER", "BALANCED_NEWSPAPER", "PARALLEL"],
        (flags & 3).into(),
    );
    let side = name(&["LEFT", "RIGHT", "MIRROR"], (flags >> 10 & 3).into());
    let count = (flags >> 2 & 0xFF).max(1);
    let gap = if flags >> 12 & 1 == 1 {
        u16_at(data, 6)
    } else {
        0
    };
    format!(
        r#"<hp:ctrl><hp:colPr id="" type="{kind}" layout="{side}" colCount="{count}" sameSz="1" sameGap="{gap}"/></hp:ctrl>"#
    )
}

fn page_setup(control: &Record) -> String {
    let data = control.data;
    let flags = u32_at(data, 4);
    let [header, footer, master, number] = [0, 1, 2, 5].map(|bit| flag(flags, bit));
    let (gap, tab, outline) = (u16_at(data, 8), u32_at(data, 14), u16_at(data, 18));
    let [page, pic, tbl, equation] = [20, 22, 24, 26].map(|at| u16_at(data, at));
    let half = tab / 2;
    let mut paper = String::new();
    if let Some(p) = control.child(PAGE) {
        let [
            width,
            height,
            left,
            right,
            top,
            bottom,
            head,
            foot,
            gutter,
            flags,
        ] = std::array::from_fn(|i| u32_at(p.data, i * 4));
        let turned = name(&["WIDELY", "NARROWLY"], flag(flags, 0));
        let binding = name(&["LEFT_ONLY", "LEFT_RIGHT", "TOP_BOTTOM"], flags >> 1 & 3);
        paper = format!(
            r#"<hp:pagePr landscape="{turned}" width="{width}" height="{height}" gutterType="{binding}"><hp:margin header="{head}" footer="{foot}" gutter="{gutter}" left="{left}" right="{right}" top="{top}" bottom="{bottom}"/></hp:pagePr>"#
        );
    }
    format!(
        r#"<hp:secPr id="" textDirection="HORIZONTAL" spaceColumns="{gap}" tabStop="{tab}" tabStopVal="{half}" tabStopUnit="HWPUNIT" outlineShapeIDRef="{outline}" memoShapeIDRef="0" textVerticalWidthHead="0" masterPageCnt="0"><hp:startNum pageStartsOn="BOTH" page="{page}" pic="{pic}" tbl="{tbl}" equation="{equation}"/><hp:visibility hideFirstHeader="{header}" hideFirstFooter="{footer}" hideFirstMasterPage="{master}" border="SHOW_ALL" fill="SHOW_ALL" hideFirstPageNum="{number}" hideFirstEmptyLine="0" showLineNumber="0"/>{paper}</hp:secPr>"#
    )
}

/// The runs of a paragraph while they are written.
struct Runs<'o> {
    out: &'o mut String,
    char: u32,
    is_open: bool,
    is_text: bool,
    pending: Vec<u16>,
}

impl Runs<'_> {
    fn open(&mut self) {
        if !self.is_open {
            put(
                self.out,
                format_args!(r#"<hp:run charPrIDRef="{}">"#, self.char),
            );
            self.is_open = true;
        }
    }

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            let text = String::from_utf16_lossy(&self.pending);
            self.pending.clear();
            self.start_text();
            self.out.push_str(&escaped(&text));
        }
    }

    fn start_text(&mut self) {
        self.open();
        if !self.is_text {
            self.out.push_str("<hp:t>");
            self.is_text = true;
        }
    }

    /// Adds an element that stands in the text, such as a tab.
    fn mark(&mut self, xml: &str) {
        self.flush();
        self.start_text();
        self.out.push_str(xml);
    }

    fn end_text(&mut self) {
        self.flush();
        if std::mem::take(&mut self.is_text) {
            self.out.push_str("</hp:t>");
        }
    }

    /// Where an object goes, between texts.
    fn object(&mut self) -> &mut String {
        self.end_text();
        self.open();
        self.out
    }

    fn end(&mut self) {
        self.end_text();
        if std::mem::take(&mut self.is_open) {
            self.out.push_str("</hp:run>");
        }
    }
}

impl Converter {
    pub fn new(images: Vec<Option<String>>) -> Self {
        Self {
            images,
            left_out: 0,
            fields: Vec::new(),
            next_field: 0,
        }
    }

    pub fn section(&mut self, records: &[Record]) -> Result<String, HwpError> {
        let mut out = format!("{XML}<hs:sec {NAMESPACES}>");
        self.paragraphs(records, &mut out)?;
        out.push_str("</hs:sec>");
        Ok(out)
    }

    fn paragraphs(&mut self, records: &[Record], out: &mut String) -> Result<(), HwpError> {
        for p in records.iter().filter(|r| r.tag == PARAGRAPH) {
            self.paragraph(p, out)?;
        }
        Ok(())
    }

    fn paragraph(&mut self, p: &Record, out: &mut String) -> Result<(), HwpError> {
        if out.len() as u64 > MAX_UNPACKED {
            return Err(HwpError::Limit);
        }
        let (shape, style) = (u16_at(p.data, 8), u8_at(p.data, 10));
        let breaks = u32::from(u8_at(p.data, 11));
        let (page, column) = (flag(breaks, 2), flag(breaks, 3));
        put(
            out,
            format_args!(
                r#"<hp:p id="0" paraPrIDRef="{shape}" styleIDRef="{style}" pageBreak="{page}" columnBreak="{column}" merged="0">"#
            ),
        );
        let formats = p.child(FORMATS).map_or(&[][..], |r| r.data);
        let formats = formats.as_chunks::<8>().0.iter();
        let mut formats = formats
            .map(|f| (u32_at(f, 0) as usize, u32_at(f, 4)))
            .peekable();
        let mut controls = p.children.iter().filter(|r| r.tag == CONTROL);
        let text = units(p.child(TEXT).map_or(&[], |r| r.data));
        let mut runs = Runs {
            out: &mut *out,
            char: formats.peek().map_or(0, |f| f.1),
            is_open: false,
            is_text: false,
            pending: Vec::new(),
        };
        let mut at = 0;
        while at < text.len() {
            while let Some((_, char)) = formats.next_if(|(start, _)| *start <= at) {
                if char != runs.char {
                    runs.end();
                    runs.char = char;
                }
            }
            let unit = text[at];
            // Controls take eight places, except for these.
            let is_char = matches!(unit, 0 | 10 | 13 | 24..);
            let inner = text.get(at + 1..at + 8).unwrap_or_default();
            at += if is_char { 1 } else { 8 };
            match unit {
                0 | 13 | 25..=29 => {}
                4 => {
                    if let Some(Some(id)) = self.fields.pop() {
                        put(
                            runs.object(),
                            format_args!(
                                r#"<hp:ctrl><hp:fieldEnd beginIDRef="{id}" fieldid="{id}"/></hp:ctrl>"#
                            ),
                        );
                    }
                }
                9 => {
                    let value = |i: usize| inner.get(i).copied().unwrap_or(0);
                    let width = u32::from(value(0)) | u32::from(value(1)) << 16;
                    let [leader, kind] = value(2).to_le_bytes();
                    runs.mark(&format!(
                        r#"<hp:tab width="{width}" leader="{leader}" type="{kind}"/>"#
                    ));
                }
                10 => runs.mark("<hp:lineBreak/>"),
                24 => runs.mark("<hp:hyphen/>"),
                30 => runs.mark("<hp:nbSpace/>"),
                31 => runs.mark("<hp:fwSpace/>"),
                1..=3 | 11 | 12 | 14..=18 | 21..=23 => {
                    if let Some(control) = controls.next() {
                        self.control(control, runs.object())?;
                    }
                }
                5..=8 | 19 | 20 => {}
                _ => runs.pending.push(unit),
            }
        }
        // Also an empty paragraph has a format.
        runs.object();
        runs.end();
        out.push_str("</hp:p>");
        Ok(())
    }

    fn control(&mut self, control: &Record, out: &mut String) -> Result<(), HwpError> {
        let data = control.data;
        let flags = u32_at(data, 4);
        match &control_id(data) {
            b"secd" => out.push_str(&page_setup(control)),
            b"cold" => out.push_str(&columns(data)),
            b"tbl " => self.table(control, out)?,
            b"gso " => self.drawing(control, out)?,
            b"eqed" => self.equation(control, out)?,
            id @ (b"head" | b"foot") => {
                let name = if id == b"head" { "header" } else { "footer" };
                let pages = self::name(&["BOTH", "EVEN", "ODD"], flags & 3);
                put(
                    out,
                    format_args!(r#"<hp:ctrl><hp:{name} id="0" applyPageType="{pages}">"#),
                );
                self.first_list(control, out)?;
                put(out, format_args!("</hp:{name}></hp:ctrl>"));
            }
            id @ (b"fn  " | b"en  ") => {
                let name = if id == b"fn  " { "footNote" } else { "endNote" };
                let (before, after) = (u16_at(data, 8), u16_at(data, 10));
                put(
                    out,
                    format_args!(
                        r#"<hp:ctrl><hp:{name} number="{flags}" prefixChar="{before}" suffixChar="{after}" instId="0">"#
                    ),
                );
                self.first_list(control, out)?;
                put(out, format_args!("</hp:{name}></hp:ctrl>"));
            }
            b"atno" => {
                let (kind, number) = (name(&COUNTED, flags & 0xF), u16_at(data, 8));
                let (format, raised) = (name(&NUMBERS, flags >> 4 & 0xFF), flag(flags, 12));
                let [user, before, after] = [10, 12, 14].map(|at| character(data, at));
                put(
                    out,
                    format_args!(
                        r#"<hp:ctrl><hp:autoNum num="{number}" numType="{kind}"><hp:autoNumFormat type="{format}" userChar="{user}" prefixChar="{before}" suffixChar="{after}" supscript="{raised}"/></hp:autoNum></hp:ctrl>"#
                    ),
                );
            }
            b"nwno" => {
                let (kind, number) = (name(&COUNTED, flags & 0xF), u16_at(data, 8));
                put(
                    out,
                    format_args!(
                        r#"<hp:ctrl><hp:newNum num="{number}" numType="{kind}"/></hp:ctrl>"#
                    ),
                );
            }
            b"pghd" => {
                let [header, footer, master, border, fill, number] =
                    [0, 1, 2, 3, 4, 5].map(|bit| flag(flags, bit));
                put(
                    out,
                    format_args!(
                        r#"<hp:ctrl><hp:pageHiding hideHeader="{header}" hideFooter="{footer}" hideMasterPage="{master}" hideBorder="{border}" hideFill="{fill}" hidePageNum="{number}"/></hp:ctrl>"#
                    ),
                );
            }
            b"pgnp" => {
                let places = [
                    "NONE",
                    "TOP_LEFT",
                    "TOP_CENTER",
                    "TOP_RIGHT",
                    "BOTTOM_LEFT",
                    "BOTTOM_CENTER",
                    "BOTTOM_RIGHT",
                    "OUTSIDE_TOP",
                    "OUTSIDE_BOTTOM",
                    "INSIDE_TOP",
                    "INSIDE_BOTTOM",
                ];
                let place = name(&places, flags >> 8 & 0xF);
                let (format, side) = (name(&NUMBERS, flags & 0xFF), character(data, 14));
                put(
                    out,
                    format_args!(
                        r#"<hp:ctrl><hp:pageNum pos="{place}" formatType="{format}" sideChar="{side}"/></hp:ctrl>"#
                    ),
                );
            }
            [b'%', kind @ ..] => self.field(kind, data, out),
            // shortcut: bookmarks, comments and text above text are left out, write them when the HWPX codec shows them
            _ => self.left_out += 1,
        }
        Ok(())
    }

    fn field(&mut self, kind: &[u8], data: &[u8], out: &mut String) {
        let kind = match kind {
            b"hlk" => "HYPERLINK",
            b"clk" => "CLICK_HERE",
            b"dte" => "DATE",
            b"ddt" => "DOC_DATE",
            b"pat" => "PATH",
            b"bmk" => "BOOKMARK",
            b"mmg" => "MAILMERGE",
            b"xrf" => "CROSSREF",
            b"fmu" => "FORMULA",
            b"smr" => "SUMMARY",
            b"usr" => "USER_INFO",
            // Its text stays.
            _ => {
                self.left_out += 1;
                return self.fields.push(None);
            }
        };
        self.next_field += 1;
        let id = self.next_field;
        self.fields.push(Some(id));
        let editable = flag(u32_at(data, 4), 0);
        let command = escaped(&text_at(data, &mut 9));
        put(
            out,
            format_args!(
                r#"<hp:ctrl><hp:fieldBegin id="{id}" type="{kind}" name="" editable="{editable}" dirty="0" zorder="-1" fieldid="{id}"><hp:parameters cnt="1" name=""><hp:stringParam name="Command">{command}</hp:stringParam></hp:parameters></hp:fieldBegin></hp:ctrl>"#
            ),
        );
    }

    fn first_list(&mut self, control: &Record, out: &mut String) -> Result<(), HwpError> {
        if let Some((list, paragraphs)) = lists(&control.children).first() {
            let (width, height) = (u32_at(list.data, 8), u32_at(list.data, 12));
            self.list(list, paragraphs, [width, height], out)?;
        }
        Ok(())
    }

    fn list(
        &mut self,
        list: &Record,
        paragraphs: &[Record],
        [width, height]: [u32; 2],
        out: &mut String,
    ) -> Result<(), HwpError> {
        let flags = u32_at(list.data, 4);
        let direction = name(&["HORIZONTAL", "VERTICAL"], flags & 7);
        let align = name(&["TOP", "CENTER", "BOTTOM"], flags >> 5 & 3);
        put(
            out,
            format_args!(
                r#"<hp:subList id="" textDirection="{direction}" lineWrap="BREAK" vertAlign="{align}" linkListIDRef="0" linkListNextIDRef="0" textWidth="{width}" textHeight="{height}" hasTextRef="0" hasNumRef="0">"#
            ),
        );
        self.paragraphs(paragraphs, out)?;
        out.push_str("</hp:subList>");
        Ok(())
    }

    /// The caption is a list in front of the object itself.
    fn caption(&mut self, before: &[Record], out: &mut String) -> Result<(), HwpError> {
        if let Some((list, paragraphs)) = lists(before).first() {
            let flags = u32_at(list.data, 8);
            let side = name(&["LEFT", "RIGHT", "TOP", "BOTTOM"], flags & 3);
            let (is_full, width) = (flag(flags, 2), u32_at(list.data, 12));
            let (gap, last) = (u16_at(list.data, 16), u32_at(list.data, 18));
            put(
                out,
                format_args!(
                    r#"<hp:caption side="{side}" fullSz="{is_full}" width="{width}" gap="{gap}" lastWidth="{last}">"#
                ),
            );
            self.list(list, paragraphs, [last, 0], out)?;
            out.push_str("</hp:caption>");
        }
        Ok(())
    }

    fn table(&mut self, control: &Record, out: &mut String) -> Result<(), HwpError> {
        let all = &control.children;
        let Some(at) = all.iter().position(|r| r.tag == TABLE) else {
            self.left_out += 1;
            return Ok(());
        };
        let data = all[at].data;
        let flags = u32_at(data, 0);
        let mut cells = lists(&all[at + 1..]);
        cells.sort_by_key(|(cell, _)| u16_at(cell.data, 10));
        let last = cells
            .last()
            .map_or(0, |(c, _)| usize::from(u16_at(c.data, 10)) + 1);
        let stored = usize::from(u16_at(data, 4));
        // A table without cells needs no rows.
        let rows = if last == 0 { 0 } else { stored.max(last) };
        let (columns, spacing) = (u16_at(data, 6), u16_at(data, 8));
        let fill = u16_at(data, 18 + stored * 2);
        // `TABLE` breaks between rows only.
        let breaks = name(&["NONE", "TABLE", "CELL"], flags & 3);
        let (repeats, wrap) = (flag(flags, 2), wrap(control.data));
        put(
            out,
            format_args!(
                r#"<hp:tbl {wrap} numberingType="TABLE" pageBreak="{breaks}" repeatHeader="{repeats}" rowCnt="{rows}" colCnt="{columns}" cellSpacing="{spacing}" borderFillIDRef="{fill}" noAdjust="0">{}"#,
                placement(control.data)
            ),
        );
        self.caption(&all[..at], out)?;
        out.push_str(&sides("inMargin", data, 10));
        let mut cells = cells.into_iter().peekable();
        for row in 0..rows {
            out.push_str("<hp:tr>");
            while let Some((cell, paragraphs)) =
                cells.next_if(|(c, _)| usize::from(u16_at(c.data, 10)) == row)
            {
                self.cell(cell, paragraphs, out)?;
            }
            out.push_str("</hp:tr>");
        }
        out.push_str("</hp:tbl>");
        Ok(())
    }

    fn cell(
        &mut self,
        cell: &Record,
        paragraphs: &[Record],
        out: &mut String,
    ) -> Result<(), HwpError> {
        let data = cell.data;
        let flags = u32_at(data, 4);
        let [has_margin, protect, header] = [16, 17, 18].map(|bit| flag(flags, bit));
        let [column, row, columns, rows] = [8, 10, 12, 14].map(|at| u16_at(data, at));
        let (width, height, fill) = (u32_at(data, 16), u32_at(data, 20), u16_at(data, 32));
        put(
            out,
            format_args!(
                r#"<hp:tc name="" header="{header}" hasMargin="{has_margin}" protect="{protect}" editable="0" dirty="0" borderFillIDRef="{fill}">"#
            ),
        );
        self.list(cell, paragraphs, [0, 0], out)?;
        let margins = sides("cellMargin", data, 24);
        put(
            out,
            format_args!(
                r#"<hp:cellAddr colAddr="{column}" rowAddr="{row}"/><hp:cellSpan colSpan="{columns}" rowSpan="{rows}"/><hp:cellSz width="{width}" height="{height}"/>{margins}</hp:tc>"#
            ),
        );
        Ok(())
    }

    fn equation(&mut self, control: &Record, out: &mut String) -> Result<(), HwpError> {
        let Some(record) = control.child(EQUATION) else {
            self.left_out += 1;
            return Ok(());
        };
        let data = record.data;
        let mut at = 4;
        let script = escaped(&text_at(data, &mut at));
        let mode = name(&["CHAR", "LINE"], flag(u32_at(data, 0), 0));
        let (size, ink) = (u32_at(data, at), color(u32_at(data, at + 4)));
        let baseline = u16_at(data, at + 8);
        at += 12;
        let version = escaped(&text_at(data, &mut at));
        let font = escaped(&text_at(data, &mut at));
        let mut tail = placement(control.data);
        self.caption(&control.children, &mut tail)?;
        let attributes = wrap(control.data);
        put(
            out,
            format_args!(
                r#"<hp:equation {attributes} numberingType="EQUATION" version="{version}" baseLine="{baseline}" textColor="{ink}" baseUnit="{size}" lineMode="{mode}" font="{font}">{tail}<hp:script>{script}</hp:script></hp:equation>"#
            ),
        );
        Ok(())
    }

    fn drawing(&mut self, control: &Record, out: &mut String) -> Result<(), HwpError> {
        let all = &control.children;
        let Some(at) = all.iter().position(|r| r.tag == SHAPE) else {
            self.left_out += 1;
            return Ok(());
        };
        let mut tail = placement(control.data);
        self.caption(&all[..at], &mut tail)?;
        // The id stands there twice, but only once in the parts of a group.
        let data = all[at].data.get(4..).unwrap_or_default();
        self.object(&all[at], data, 0, &wrap(control.data), &tail, out)
    }

    /// Writes a shape, a picture or a group between its attributes and its place.
    // shortcut: text art and videos are left out, write them when a sample shows their records
    fn object(
        &mut self,
        record: &Record,
        data: &[u8],
        level: u32,
        attributes: &str,
        tail: &str,
        out: &mut String,
    ) -> Result<(), HwpError> {
        let (kind, tag) = match &control_id(data) {
            b"$con" => ("container", SHAPE),
            b"$rec" => ("rect", 63),
            b"$ell" => ("ellipse", 64),
            b"$lin" => ("line", 62),
            b"$arc" => ("arc", 65),
            b"$pol" => ("polygon", 66),
            b"$cur" => ("curve", 67),
            b"$ole" => ("ole", 68),
            _ => ("pic", PICTURE),
        };
        let mut content = String::new();
        let mut more = String::new();
        if kind == "container" {
            for part in record.children.iter().filter(|r| r.tag == tag) {
                let attributes = r#"id="0" zOrder="0" textWrap="TOP_AND_BOTTOM" textFlow="BOTH_SIDES" lock="0" dropcapstyle="None""#;
                self.object(part, part.data, level + 1, attributes, "", &mut content)?;
            }
        } else {
            let own = record.child(tag).map(|r| r.data);
            let is_written = match own {
                Some(own) if kind == "pic" => self.picture(own, &mut content),
                Some(own) if kind == "ole" => self.embedded(own, &mut more, &mut content),
                Some(own) => {
                    self.shape(record, data, (kind, own), &mut content)?;
                    true
                }
                None => false,
            };
            if !is_written {
                self.left_out += 1;
                return Ok(());
            }
            match kind {
                "pic" => more.push_str(r#" reverse="0""#),
                "rect" => {
                    let ratio = u8_at(own.unwrap_or_default(), 0);
                    put(&mut more, format_args!(r#" ratio="{ratio}""#));
                }
                "arc" => {
                    let kinds = ["NORMAL", "PIE", "CHORD"];
                    let kind = name(&kinds, u8_at(own.unwrap_or_default(), 0).into());
                    put(&mut more, format_args!(r#" type="{kind}""#));
                }
                _ => {}
            }
        }
        let [x, y] = [4, 8].map(|at| i32_at(data, at));
        let [width, height, now_width, now_height] = [16, 20, 24, 28].map(|at| u32_at(data, at));
        let [mirrored, upside_down] = [0, 1].map(|bit| flag(u32_at(data, 32), bit));
        let matrices = matrices(data);
        put(
            out,
            format_args!(
                r#"<hp:{kind} {attributes} numberingType="PICTURE" href="" groupLevel="{level}" instid="0"{more}><hp:offset x="{x}" y="{y}"/><hp:orgSz width="{width}" height="{height}"/><hp:curSz width="{now_width}" height="{now_height}"/><hp:flip horizontal="{mirrored}" vertical="{upside_down}"/>{matrices}{content}{tail}</hp:{kind}>"#
            ),
        );
        Ok(())
    }

    fn shape(
        &mut self,
        record: &Record,
        data: &[u8],
        (kind, points): (&str, &[u8]),
        out: &mut String,
    ) -> Result<(), HwpError> {
        // The line and the filling stand behind the matrices, of which there may be more pairs.
        let look = 96 + 96 * usize::from(u16_at(data, 46));
        let flags = u32_at(data, look + 8);
        let style = line((flags & 0x3F) as u8);
        let tips = [
            "NORMAL",
            "ARROW",
            "SPEAR",
            "CONCAVE_ARROW",
            "EMPTY_DIAMOND",
            "EMPTY_CIRCLE",
            "EMPTY_BOX",
        ];
        let [head, tail] = [10, 16].map(|at| name(&tips, (flags >> at) & 0x3F));
        let [head_fill, tail_fill] = [30, 31].map(|bit| flag(flags, bit));
        let (ink, thick) = (color(u32_at(data, look)), u32_at(data, look + 4));
        put(
            out,
            format_args!(
                r#"<hp:lineShape color="{ink}" width="{thick}" style="{style}" headStyle="{head}" tailStyle="{tail}" headfill="{head_fill}" tailfill="{tail_fill}"/>"#
            ),
        );
        let look = data.get(look + 13..).unwrap_or_default();
        out.push_str(&brush(look, &self.images));
        out.push_str(&shadow(look));
        if let Some((list, paragraphs)) = lists(&record.children).first() {
            let last = u32_at(list.data, 16);
            put(
                out,
                format_args!(r#"<hp:drawText lastWidth="{last}" name="" editable="0">"#),
            );
            self.list(list, paragraphs, [last, 0], out)?;
            out.push_str(&sides("textMargin", list.data, 8));
            out.push_str("</hp:drawText>");
        }
        let (skipped, most) = match kind {
            "rect" => (1, 4),
            "line" => (0, 2),
            "arc" => (1, 3),
            "ellipse" => (0, 0),
            _ => (4, u32_at(points, 0) as usize),
        };
        let (pairs, _) = points.get(skipped..).unwrap_or_default().as_chunks::<8>();
        // Behind the points of a curve stands whether each part is bent.
        let kinds = skipped.saturating_add(most.saturating_mul(8));
        let kinds = points.get(kinds..).unwrap_or_default();
        let points = pairs.iter().take(most);
        let points: Vec<_> = points.map(|p| (i32_at(p, 0), i32_at(p, 4))).collect();
        if kind == "curve" {
            for (i, ends) in points.windows(2).enumerate() {
                let [(x1, y1), (x2, y2)] = [ends[0], ends[1]];
                let bend = name(&["LINE", "CURVE"], u8_at(kinds, i).into());
                put(
                    out,
                    format_args!(
                        r#"<hp:seg type="{bend}" x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}"/>"#
                    ),
                );
            }
        } else {
            for (i, (x, y)) in points.iter().enumerate() {
                let name = match (kind, i) {
                    ("line", 0) => "startPt".into(),
                    ("line", _) => "endPt".into(),
                    ("arc", 0) => "center".into(),
                    ("arc", i) => format!("ax{i}"),
                    ("rect", i) => format!("pt{i}"),
                    _ => "pt".into(),
                };
                put(out, format_args!(r#"<hc:{name} x="{x}" y="{y}"/>"#));
            }
        }
        Ok(())
    }

    /// Returns whether the file has the embedded object.
    fn embedded(&self, data: &[u8], attributes: &mut String, out: &mut String) -> bool {
        let number = usize::from(u16_at(data, 12)).checked_sub(1);
        let Some(Some(object)) = number.and_then(|n| self.images.get(n)) else {
            return false;
        };
        put(
            attributes,
            format_args!(
                r#" objectType="EMBEDDED" binaryItemIDRef="{object}" hasMoniker="0" drawAspect="CONTENT" eqBaseLine="0""#
            ),
        );
        let [width, height] = [4, 8].map(|at| u32_at(data, at));
        put(
            out,
            format_args!(r#"<hc:extent x="{width}" y="{height}"/>"#),
        );
        true
    }

    /// Returns whether the file has the picture.
    fn picture(&self, data: &[u8], out: &mut String) -> bool {
        let number = usize::from(u16_at(data, 71)).checked_sub(1);
        let Some(Some(image)) = number.and_then(|n| self.images.get(n)) else {
            return false;
        };
        let [left, top, right, bottom] = [44, 48, 52, 56].map(|at| u32_at(data, at));
        // shortcut: pictures with effects are shown uncropped, read the effects to find the full size behind them
        let full = match u32_at(data, 78) {
            0 => [u32_at(data, 82), u32_at(data, 86)],
            _ => [0; 2],
        };
        let full = match full {
            [0, _] | [_, 0] => String::new(),
            [w, h] => format!(r#"<hp:imgDim dimwidth="{w}" dimheight="{h}"/>"#),
        };
        let (bright, contrast) = (u8_at(data, 68) as i8, u8_at(data, 69) as i8);
        let effects = ["REAL_PIC", "GRAY_SCALE", "BLACK_WHITE"];
        let effect = name(&effects, u8_at(data, 70).into());
        let margins = sides("inMargin", data, 60);
        put(
            out,
            format_args!(
                r#"<hp:imgClip left="{left}" right="{right}" top="{top}" bottom="{bottom}"/>{margins}{full}<hc:img binaryItemIDRef="{image}" bright="{bright}" contrast="{contrast}" effect="{effect}" alpha="0"/>"#
            ),
        );
        true
    }
}

/// A single character, or nothing when there is none.
fn character(data: &[u8], at: usize) -> String {
    escaped(&String::from_utf16_lossy(&[u16_at(data, at)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_that_fill_shapes_come_after_colors() {
        let ints = |v: &[u32]| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
        let images = [None, Some("image2".to_owned())];
        let gradient = [vec![1], ints(&[0, 50, 50, 255, 2, 0, 0])].concat();
        let picture = |mode, number| vec![mode, 0, 0, 0, number, 0];
        let data = [ints(&[7, 0, 0, 0]), gradient, picture(5, 2)].concat();
        let whole = r#"<hc:imgBrush mode="TOTAL"><hc:img binaryItemIDRef="image2""#;
        assert!(brush(&data, &images).contains(whole));
        for end in 0..data.len() {
            brush(&data[..end], &images);
        }
        // The picture is missing, or there is none of that number.
        for number in [0, 1, 3] {
            let data = [ints(&[2]), picture(5, number)].concat();
            assert_eq!(brush(&data, &images), "");
        }
    }
}
