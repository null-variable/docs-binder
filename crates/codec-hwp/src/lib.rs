//! HWP 5.x reader. The file is turned into a HWPX package, which has the same concepts, so that
//! one codec reads, edits and saves both. The original file is never written.

mod body;
mod info;
mod record;

use std::io::{self, Cursor, Read, Seek, Write};

use body::Converter;
use flate2::read::DeflateDecoder;
use record::{records, u32_at};
use zip::{CompressionMethod, ZipWriter, result::ZipError, write::SimpleFileOptions};

/// All streams of a file together, and the XML made from them.
const MAX_UNPACKED: u64 = 512 << 20;
const SIGNATURE: &[u8] = b"HWP Document File";

#[derive(Debug, thiserror::Error)]
pub enum HwpError {
    #[error("the file is damaged: {0}")]
    Read(#[from] io::Error),
    #[error("the file is not a HWP document")]
    NotHwp,
    #[error("documents of Hangul 97 and older cannot be opened")]
    TooOld,
    #[error("the document is protected with a password or DRM")]
    Encrypted,
    // shortcut: they are not decrypted, do that when documents can be opened for viewing only
    #[error("documents saved for distribution cannot be opened yet")]
    Distribution,
    #[error("invalid document: {0}")]
    Malformed(&'static str),
    #[error("the document is too large")]
    Limit,
    #[error(transparent)]
    Write(#[from] ZipError),
}

pub struct Converted {
    /// A complete HWPX file.
    pub hwpx: Vec<u8>,
    /// How many objects, such as text art and comments, are not in it.
    pub left_out: usize,
}

/// Whether the content may be a HWP file, whatever its name says.
// shortcut: other compound files such as DOC are taken for damaged HWP files, tell them apart when one of them can be read
pub fn is_hwp(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1])
        || bytes.starts_with(SIGNATURE)
}

fn unpack(source: impl Read, compressed: bool, budget: &mut u64) -> Result<Vec<u8>, HwpError> {
    let mut out = Vec::new();
    let most = *budget + 1;
    if compressed {
        let source = DeflateDecoder::new(source);
        source.take(most).read_to_end(&mut out)?;
    } else {
        source.take(most).read_to_end(&mut out)?;
    }
    *budget = budget
        .checked_sub(out.len() as u64)
        .ok_or(HwpError::Limit)?;
    Ok(out)
}

fn stream<F: Read + Seek>(
    file: &mut cfb::CompoundFile<F>,
    name: &str,
    compressed: bool,
    budget: &mut u64,
) -> Result<Vec<u8>, HwpError> {
    unpack(file.open_stream(name)?, compressed, budget)
}

pub fn to_hwpx(bytes: &[u8]) -> Result<Converted, HwpError> {
    if bytes.starts_with(SIGNATURE) {
        return Err(HwpError::TooOld);
    }
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes))?;
    let mut budget = MAX_UNPACKED;
    if !file.is_stream("/FileHeader") {
        return Err(HwpError::NotHwp);
    }
    let head = stream(&mut file, "/FileHeader", false, &mut budget)?;
    if !head.starts_with(SIGNATURE) {
        return Err(HwpError::NotHwp);
    }
    let flags = u32_at(&head, 36);
    // Password, DRM, and encryption or DRM with a certificate.
    if flags & (1 << 1 | 1 << 4 | 1 << 8 | 1 << 10) != 0 {
        return Err(HwpError::Encrypted);
    }
    if flags & 1 << 2 != 0 {
        return Err(HwpError::Distribution);
    }
    let compressed = flags & 1 != 0;

    let data = stream(&mut file, "/DocInfo", compressed, &mut budget)?;
    let info = records(&data)?;
    let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
    let mut items = String::new();
    let mut images = Vec::new();
    for binary in info::binaries(&info) {
        let number = images.len() + 1;
        let Some(binary) = binary else {
            images.push(None);
            continue;
        };
        let packed = binary.compressed.unwrap_or(compressed);
        let data = match stream(&mut file, &binary.stream, packed, &mut budget) {
            Ok(data) => data,
            Err(HwpError::Limit) => return Err(HwpError::Limit),
            // A missing or broken file only leaves its picture out.
            Err(_) => {
                images.push(None);
                continue;
            }
        };
        let (id, extension) = (format!("image{number}"), binary.extension);
        let name = format!("BinData/{id}.{extension}");
        let group = match extension.as_str() {
            "ole" => "application",
            _ => "image",
        };
        items.push_str(&format!(
            r#"<opf:item id="{id}" href="{name}" media-type="{group}/{extension}" isEmbeded="1"/>"#
        ));
        parts.push((name, data));
        images.push(Some(id));
    }

    let mut converter = Converter::new(images);
    let mut spine = String::new();
    let mut count = 0;
    loop {
        let name = format!("/BodyText/Section{count}");
        if !file.is_stream(&name) {
            break;
        }
        let data = stream(&mut file, &name, compressed, &mut budget)?;
        let xml = converter.section(&records(&data)?)?;
        budget = budget
            .checked_sub(xml.len() as u64)
            .ok_or(HwpError::Limit)?;
        let name = format!("Contents/section{count}.xml");
        items.push_str(&format!(
            r#"<opf:item id="section{count}" href="{name}" media-type="application/xml"/>"#
        ));
        spine.push_str(&format!(
            r#"<opf:itemref idref="section{count}" linear="yes"/>"#
        ));
        parts.push((name, xml.into_bytes()));
        count += 1;
    }
    if count == 0 {
        return Err(HwpError::Malformed("the document has no sections"));
    }
    let header = info::header(&info, count);
    parts.push(("Contents/header.xml".into(), header.into_bytes()));
    parts.push(("Contents/content.hpf".into(), format!(
        r#"{XML}<opf:package xmlns:opf="http://www.idpf.org/2007/opf/" version="" unique-identifier="" id=""><opf:metadata><opf:title/><opf:language>ko</opf:language></opf:metadata><opf:manifest><opf:item id="header" href="Contents/header.xml" media-type="application/xml"/>{items}<opf:item id="settings" href="settings.xml" media-type="application/xml"/></opf:manifest><opf:spine><opf:itemref idref="header" linear="yes"/>{spine}</opf:spine></opf:package>"#
    ).into_bytes()));
    for (name, text) in [
        ("version.xml", VERSION),
        ("settings.xml", SETTINGS),
        ("META-INF/container.xml", CONTAINER),
        ("META-INF/manifest.xml", MANIFEST),
        // Saving an edited document fills it.
        ("Preview/PrvText.txt", ""),
    ] {
        parts.push((name.into(), text.as_bytes().to_vec()));
    }

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    // Readers find the type of the package at a fixed place, so it is first and not compressed.
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    zip.start_file("mimetype", stored)?;
    zip.write_all(b"application/hwp+zip")?;
    for (name, data) in parts {
        let packed = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file(name, packed)?;
        zip.write_all(&data)?;
    }
    Ok(Converted {
        hwpx: zip.finish()?.into_inner(),
        left_out: converter.left_out,
    })
}

const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes" ?>"#;
/// Namespaces of the header and the sections.
const NAMESPACES: &str = r#"xmlns:hp="http://www.hancom.co.kr/hwpml/2011/paragraph" xmlns:hs="http://www.hancom.co.kr/hwpml/2011/section" xmlns:hc="http://www.hancom.co.kr/hwpml/2011/core" xmlns:hh="http://www.hancom.co.kr/hwpml/2011/head""#;
const VERSION: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes" ?><hv:HCFVersion xmlns:hv="http://www.hancom.co.kr/hwpml/2011/version" tagetApplication="WORDPROCESSOR" major="5" minor="1" micro="0" buildNumber="1" os="1" xmlVersion="1.4" application="docs-binder" appVersion="0.1.0"/>"#;
const SETTINGS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes" ?><ha:HWPApplicationSetting xmlns:ha="http://www.hancom.co.kr/hwpml/2011/app"><ha:CaretPosition listIDRef="0" paraIDRef="0" pos="0"/></ha:HWPApplicationSetting>"#;
const CONTAINER: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes" ?><ocf:container xmlns:ocf="urn:oasis:names:tc:opendocument:xmlns:container"><ocf:rootfiles><ocf:rootfile full-path="Contents/content.hpf" media-type="application/hwpml-package+xml"/></ocf:rootfiles></ocf:container>"#;
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes" ?><odf:manifest xmlns:odf="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"/>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use codec_hwpx::Hwpx;
    use model::{Align, Block, CellAlign, Field, LineSpacing, NumberStyle, Profile};

    fn record(tag: u32, level: u32, data: &[u8]) -> Vec<u8> {
        let head = (tag + 16) | level << 10 | (data.len() as u32) << 20;
        [&head.to_le_bytes()[..], data].concat()
    }

    fn shorts(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn ints(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn text(value: &str) -> Vec<u8> {
        let units: Vec<u16> = value.encode_utf16().collect();
        [shorts(&[units.len() as u16]), shorts(&units)].concat()
    }

    /// A paragraph with text in one or more character formats.
    fn paragraph(level: u32, units: &[u16], formats: &[u32]) -> Vec<u8> {
        let head = [
            ints(&[units.len() as u32, 0]),
            shorts(&[0, 0, 1, 0, 0]),
            ints(&[0]),
        ];
        [
            record(50, level, &head.concat()),
            record(51, level + 1, &shorts(units)),
            record(52, level + 1, &ints(formats)),
        ]
        .concat()
    }

    fn control(id: &[u8; 4]) -> [u8; 4] {
        let mut id = *id;
        id.reverse();
        id
    }

    fn info() -> Vec<u8> {
        let mut counts = [0; 15];
        (counts[1], counts[2], counts[8], counts[9]) = (1, 1, 1, 2);
        (counts[10], counts[13], counts[14]) = (1, 1, 1);
        let char_shape = |flags: u32| {
            let sizes = [[100u8; 7], [0; 7], [100; 7], [0; 7]].concat();
            let rest = ints(&[1200, flags]);
            let colors = [&[0, 0][..], &ints(&[0x0000_00C0, 0, 0xFFFF_FFFF, 0])].concat();
            [shorts(&[0; 7]), sizes, rest, colors].concat()
        };
        let line = [&[1u8, 7][..], &ints(&[0])].concat();
        let borders = [
            shorts(&[0]),
            line.repeat(5),
            ints(&[1, 0x0033_2211, 0, u32::MAX, 0]),
        ];
        // Centered, with a first line that hangs out.
        let lengths = ints(&[3 << 2, 2000, 0, -2000i32 as u32, 400, 0, 160]);
        let layout = [lengths, shorts(&[0; 7]), ints(&[0, 0, 180])].concat();
        let style = [text("바탕글"), text("Normal"), vec![0, 0], shorts(&[0; 3])].concat();
        [
            record(0, 0, &shorts(&[1; 13])),
            record(1, 0, &ints(&counts)),
            record(3, 1, &[vec![0], text("바탕 & 돋움")].concat()),
            record(3, 1, &[vec![0], text("Arial")].concat()),
            record(4, 1, &borders.concat()),
            record(5, 1, &char_shape(0)),
            record(5, 1, &char_shape(2)),
            record(6, 1, &ints(&[0, 0])),
            record(9, 1, &layout),
            record(10, 1, &style),
        ]
        .concat()
    }

    fn body() -> Vec<u8> {
        let object = |code: u16| [code, 0, 0, 0, 0, 0, 0, code];
        let page = ints(&[59528, 84188, 8504, 8504, 5668, 4252, 4252, 4252, 0, 0]);
        let setup = [&control(b"secd")[..], &[0; 10], &ints(&[8000]), &[0; 10]].concat();
        let number = [
            &control(b"atno")[..],
            &ints(&[2 << 4]),
            &shorts(&[1, 0, 0, 0]),
        ]
        .concat();
        let place = [
            &control(b"tbl ")[..],
            &ints(&[1 | 1 << 21, 0, 0, 10000, 2000, 0]),
        ]
        .concat();
        let place = [place, shorts(&[0; 4]), ints(&[0, 0]), shorts(&[0])].concat();
        let grid = [ints(&[2]), shorts(&[1, 2, 0, 500, 500, 100, 100, 2, 1, 0])].concat();
        let cell = |column: u16| {
            let place = shorts(&[column, 0, 1, 1]);
            let look = shorts(&[0, 0, 0, 0, 1]);
            [ints(&[1, 1 << 5]), place, ints(&[5000, 2000]), look].concat()
        };
        let letters = |t: &str| t.encode_utf16().collect::<Vec<_>>();
        let first = [&object(2)[..], &letters("가<나"), &object(18), &[13]].concat();
        [
            paragraph(0, &first, &[0, 0, 10, 1]),
            record(55, 1, &setup),
            record(57, 2, &page),
            record(55, 1, &number),
            paragraph(0, &[&object(11)[..], &object(11), &[13]].concat(), &[0, 0]),
            record(55, 1, &place),
            record(61, 2, &grid),
            record(56, 2, &cell(0)),
            paragraph(2, &letters("왼\r"), &[0, 0]),
            record(56, 2, &cell(1)),
            paragraph(2, &letters("오\r"), &[0, 0]),
            // A shape that is no picture.
            record(55, 1, &control(b"gso ")),
        ]
        .concat()
    }

    fn file(flags: u32, info: &[u8], body: &[u8]) -> Vec<u8> {
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        file.create_storage("/BodyText").unwrap();
        let mut head = SIGNATURE.to_vec();
        head.resize(32, 0);
        head.extend(ints(&[0x0500_0304, flags]));
        for (name, data) in [
            ("/FileHeader", &head[..]),
            ("/DocInfo", info),
            ("/BodyText/Section0", body),
        ] {
            let mut stream = file.create_stream(name).unwrap();
            stream.write_all(data).unwrap();
        }
        file.flush().unwrap();
        file.into_inner().into_inner()
    }

    #[test]
    fn text_formats_pages_and_tables_arrive() {
        let converted = to_hwpx(&file(0, &info(), &body())).unwrap();
        assert_eq!(converted.left_out, 1);
        let hwpx = Hwpx::open(converted.hwpx).unwrap();
        let d = hwpx.document();
        let texts: Vec<_> = d.paragraphs().iter().map(|p| p.text()).collect();
        assert_eq!(texts, ["가<나\u{FFFC}", "왼", "오"]);
        assert_eq!(d.styles.profile, Profile::Hwp);
        assert_eq!(d.styles.default_tab, Some(800));
        let page = d.styles.last_section;
        assert_eq!((page.width, page.left), (11905, 1700));
        let fields: Vec<_> = d.styles.fields.values().collect();
        assert_eq!(fields, [&Field::Page(Some(NumberStyle::UpperRoman))]);

        let p = d.paragraphs()[0];
        let looks = p.inlines.iter().filter_map(|i| match i {
            model::Inline::Text { text, format } if !text.is_empty() => {
                let look = d.styles.resolve(p, format);
                Some((text.as_str(), look.bold, look.color, look.half_points))
            }
            _ => None,
        });
        let red = Some(0xC0_0000);
        let expected = [
            ("가<", Some(false), red, Some(24)),
            ("나", Some(true), red, Some(24)),
        ];
        assert_eq!(looks.collect::<Vec<_>>(), expected);
        let font = d.styles.resolve(p, &Default::default()).east_asian_font;
        assert_eq!(font.as_deref(), Some("바탕 & 돋움"));
        let layout = d.styles.layout(p);
        assert_eq!(layout.align, Some(Align::Center));
        assert_eq!(
            (layout.indent_left, layout.first_line),
            (Some(400), Some(-200))
        );
        assert_eq!(layout.space_before, Some(40));
        assert_eq!(layout.line_spacing, Some(LineSpacing::Multiple(432)));

        let table = d.blocks.iter().find_map(|b| match &**b {
            Block::Table(t) => Some(t),
            Block::Paragraph(_) => None,
        });
        let table = table.unwrap();
        assert_eq!(table.columns, [1000, 1000]);
        let cell = &table.rows[0].cells[0];
        assert_eq!(cell.align, CellAlign::Center);
        assert_eq!((cell.margins.left, cell.margins.top), (100, 20));
        assert_eq!(cell.fill, Some(0x11_2233));
        // Half a millimeter.
        assert_eq!(cell.borders.top.unwrap().width, 142);
    }

    #[test]
    fn equations_arrive_with_their_script() {
        let object = [11, 0, 0, 0, 0, 0, 0, 11];
        let flags = 1 | 4 << 15 | 2 << 18;
        let place = [&control(b"eqed")[..], &ints(&[flags, 0, 0, 5000, 2500, 0])].concat();
        let place = [place, shorts(&[0; 4]), ints(&[7, 0]), shorts(&[0])].concat();
        let string = |text: &str| {
            let units: Vec<_> = text.encode_utf16().collect();
            [shorts(&[units.len() as u16]), shorts(&units)].concat()
        };
        let script = string("a<b");
        let look = [ints(&[1200, 0x00FF_0000]), shorts(&[89, 0])].concat();
        let equation = [ints(&[0]), script, look, string("Version 60"), string("")].concat();
        let body = [
            paragraph(0, &[&object[..], &[13]].concat(), &[0, 0]),
            record(55, 1, &place),
            record(72, 2, &equation),
        ]
        .concat();
        let converted = to_hwpx(&file(0, &info(), &body)).unwrap();
        assert_eq!(converted.left_out, 0);
        let hwpx = Hwpx::open(converted.hwpx).unwrap();
        let image = hwpx.document().styles.images.values().next().unwrap();
        assert_eq!((image.width, image.height), (1000, 500));
        let expected = model::Equation {
            script: "a<b".into(),
            size: 1200,
            color: 0xFF,
            baseline: 89,
        };
        assert_eq!(image.shape.as_ref().unwrap().equation, Some(expected));
        for end in 0..body.len() {
            let _ = to_hwpx(&file(0, &info(), &body[..end]));
        }
    }

    #[test]
    fn shapes_arrive_with_their_text() {
        let object = [11, 0, 0, 0, 0, 0, 0, 11];
        // In the text, 5000 by 2500 and not relative to anything.
        let flags = 1 | 4 << 15 | 2 << 18;
        let place = [&control(b"gso ")[..], &ints(&[flags, 0, 0, 5000, 2500, 0])].concat();
        let place = [place, shorts(&[0; 4]), ints(&[7, 0]), shorts(&[0])].concat();
        let sizes = [ints(&[1000, 500, 5000, 2500, 0]), vec![0; 10], shorts(&[1])].concat();
        let look = [ints(&[0x00FF_0000, 33, 0x4001_1801]), vec![0]].concat();
        let fill = ints(&[1, 0x0000_00FF, u32::MAX, u32::MAX, 0]);
        // How clear the filling is, and a shadow to the lower right.
        let shadow = [vec![0], ints(&[4, 0x00B2_B2B2, 100, 0, 0]), vec![0, 9]].concat();
        let fill = [fill, shadow].concat();
        let id = control(b"$rec");
        let shape = [&id[..], &id, &[0; 12], &sizes, &[0; 144], &look, &fill].concat();
        let list = [
            ints(&[1, 1 << 5]),
            shorts(&[50, 100, 150, 200]),
            ints(&[5000]),
        ]
        .concat();
        let corners = [vec![0], ints(&[0, 0, 1000, 0, 1000, 500, 0, 500])].concat();
        let letters: Vec<_> = "안\r".encode_utf16().collect();
        let body = [
            paragraph(0, &[&object[..], &[13]].concat(), &[0, 0]),
            record(55, 1, &place),
            record(60, 2, &shape),
            record(56, 3, &list),
            paragraph(3, &letters, &[0, 0]),
            record(63, 3, &corners),
        ]
        .concat();
        let converted = to_hwpx(&file(0, &info(), &body)).unwrap();
        assert_eq!(converted.left_out, 0);
        let hwpx = Hwpx::open(converted.hwpx).unwrap();
        let image = hwpx.document().styles.images.values().next().unwrap();
        assert_eq!((image.width, image.height), (1000, 500));
        let shape = image.shape.as_ref().unwrap();
        let points = vec![(0, 0), (21600, 0), (21600, 21600), (0, 21600)];
        let is_closed = true;
        assert_eq!(shape.outline, model::Outline::Corners { points, is_closed });
        assert_eq!(shape.fill, Some(0xFF_0000));
        let line = shape.line.unwrap();
        assert_eq!((line.width, line.color), (33, 0xFF));
        let tips = shape.tips.map(|t| t.map(|t| (t.kind, t.is_filled)));
        let expected = [(model::TipKind::Box, true), (model::TipKind::Arrow, false)];
        assert_eq!(tips, expected.map(Some));
        let shadow = model::Shadow {
            x: 667,
            y: 567,
            color: 0xB2_B2B2,
            clear: 9,
        };
        assert_eq!(shape.shadow, Some(shadow));
        assert_eq!(shape.align, CellAlign::Center);
        assert_eq!((shape.margins.left, shape.margins.bottom), (10, 40));
        assert_eq!(shape.text.as_ref().unwrap().paragraphs()[0].text(), "안");

        // The corners come last, after how round they are.
        let mut round = body.clone();
        round[body.len() - corners.len()] = 50;
        let round = to_hwpx(&file(0, &info(), &round)).unwrap();
        let round = Hwpx::open(round.hwpx).unwrap();
        let image = round.document().styles.images.values().next().unwrap();
        let outline = &image.shape.as_ref().unwrap().outline;
        assert!(matches!(outline, model::Outline::Corners { points, .. } if points.len() == 36));
        for end in 0..body.len() {
            let _ = to_hwpx(&file(0, &info(), &body[..end]));
        }
    }

    #[test]
    fn groups_arrive_with_their_parts() {
        let object = [11, 0, 0, 0, 0, 0, 0, 11];
        let flags = 1 | 4 << 15 | 2 << 18;
        let place = [&control(b"gso ")[..], &ints(&[flags, 0, 0, 5000, 2500, 0])].concat();
        let place = [place, shorts(&[0; 4]), ints(&[7, 0]), shorts(&[0])].concat();
        let matrix = |x: f64, dx: f64, dy: f64| -> Vec<u8> {
            let values = [x, 0., dx, 0., 1., dy];
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        };
        let one = matrix(1., 0., 0.);
        let sizes = |w, h, pairs| [ints(&[w, h, w, h, 0]), vec![0; 10], shorts(&[pairs])].concat();
        let id = control(b"$con");
        let whole = sizes(5000, 2500, 1);
        let group = [&id[..], &id, &[0; 12], &whole, &one, &one, &one].concat();
        let start = [&control(b"$arc")[..], &ints(&[500, 100]), &shorts(&[1, 1])].concat();
        // The second pair makes it twice as wide.
        let moved = [matrix(1., 500., 100.), one.clone(), one.clone()].concat();
        let scaled = [matrix(2., 0., 0.), one].concat();
        let look = [ints(&[0, 33, 1]), vec![0], ints(&[0])].concat();
        let part = [start, sizes(1000, 500, 2), moved, scaled, look].concat();
        let arc = [vec![1], ints(&[0, 0, 0, 500, 1000, 0])].concat();
        let body = [
            paragraph(0, &[&object[..], &[13]].concat(), &[0, 0]),
            record(55, 1, &place),
            record(60, 2, &group),
            record(60, 3, &part),
            record(65, 4, &arc),
        ]
        .concat();
        let converted = to_hwpx(&file(0, &info(), &body)).unwrap();
        assert_eq!(converted.left_out, 0);
        let hwpx = Hwpx::open(converted.hwpx).unwrap();
        let group = hwpx.document().styles.images.values().next().unwrap();
        assert_eq!((group.width, group.height), (1000, 500));
        let parts = &group.shape.as_ref().unwrap().parts;
        assert_eq!(parts.len(), 1);
        let image = &parts[0].image;
        let place = (parts[0].x, parts[0].y, image.width, image.height);
        assert_eq!(place, (100, 20, 400, 100));
        let model::Outline::Corners { points, is_closed } = &image.shape.as_ref().unwrap().outline
        else {
            panic!("not an arc");
        };
        assert_eq!((points[0], points[32]), ((0, 21600), (21600, 0)));
        assert!(is_closed);
        for end in 0..body.len() {
            let _ = to_hwpx(&file(0, &info(), &body[..end]));
        }
    }

    #[test]
    fn embedded_objects_arrive_with_their_file() {
        let object = [11, 0, 0, 0, 0, 0, 0, 11];
        let place = [&control(b"gso ")[..], &ints(&[1, 0, 0, 5000, 2500, 0])].concat();
        let place = [place, shorts(&[0; 4]), ints(&[7, 0]), shorts(&[0])].concat();
        let id = control(b"$ole");
        let shape = [&id[..], &id, &[0; 188]].concat();
        let body = |number: u16| {
            let ole = [ints(&[1, 5000, 2500]), shorts(&[number]), vec![0; 12]].concat();
            [
                paragraph(0, &[&object[..], &[13]].concat(), &[0, 0]),
                record(55, 1, &place),
                record(60, 2, &shape),
                record(68, 3, &ole),
            ]
            .concat()
        };
        let binary = [shorts(&[2, 1]), text("OLE")].concat();
        let info = [info(), record(2, 1, &binary)].concat();
        let convert = |number| {
            let bytes = file(0, &info, &body(number));
            let mut file = cfb::CompoundFile::open(Cursor::new(bytes)).unwrap();
            file.create_storage("/BinData").unwrap();
            let mut stream = file.create_stream("/BinData/BIN0001.OLE").unwrap();
            stream.write_all(b"object").unwrap();
            drop(stream);
            file.flush().unwrap();
            to_hwpx(&file.into_inner().into_inner()).unwrap()
        };
        let converted = convert(1);
        assert_eq!(converted.left_out, 0);
        let mut zip = zip::ZipArchive::new(Cursor::new(converted.hwpx)).unwrap();
        let mut read = |name: &str| {
            let mut out = String::new();
            zip.by_name(name).unwrap().read_to_string(&mut out).unwrap();
            out
        };
        assert_eq!(read("BinData/image1.ole"), "object");
        let section = read("Contents/section0.xml");
        assert!(section.contains("<hp:ole ") && section.contains(r#"binaryItemIDRef="image1""#));
        // There is no second file.
        assert_eq!(convert(2).left_out, 1);
    }

    #[test]
    fn damaged_and_protected_files_are_refused() {
        let open = |flags| to_hwpx(&file(flags, &info(), &body())).err();
        assert!(matches!(open(2), Some(HwpError::Encrypted)));
        assert!(matches!(open(4), Some(HwpError::Distribution)));
        let old = to_hwpx(b"HWP Document File V3.00 \x1a").err();
        assert!(matches!(old, Some(HwpError::TooOld)));

        // No part of a file may crash the reader.
        let (info, body) = (info(), body());
        for end in 0..body.len() {
            let _ = to_hwpx(&file(0, &info, &body[..end]));
        }
        for end in 0..info.len() {
            let _ = to_hwpx(&file(0, &info[..end], &body));
        }
        let deep: Vec<u8> = (0..200).flat_map(|level| record(50, level, &[])).collect();
        let deep = to_hwpx(&file(0, &info, &deep)).err();
        assert!(matches!(deep, Some(HwpError::Malformed(_))));

        let mut budget = 1000;
        let packed = flate2::read::DeflateEncoder::new(&[0; 5000][..], Default::default());
        assert!(matches!(
            unpack(packed, true, &mut budget),
            Err(HwpError::Limit)
        ));
    }
}
