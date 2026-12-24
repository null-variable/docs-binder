//! Tag records, which `DocInfo` and the sections consist of. Numbers past the end of a record
//! read as 0, as older versions wrote shorter ones.

use quick_xml::escape::escape;

use crate::HwpError;

/// Tables in tables take a few levels each.
const MAX_LEVEL: u32 = 100;

pub struct Record<'a> {
    /// Counted from the first tag of documents, `HWPTAG_BEGIN`.
    pub tag: u32,
    pub data: &'a [u8],
    pub children: Vec<Record<'a>>,
}

impl<'a> Record<'a> {
    pub fn child(&self, tag: u32) -> Option<&Record<'a>> {
        self.children.iter().find(|c| c.tag == tag)
    }
}

pub fn records(data: &[u8]) -> Result<Vec<Record<'_>>, HwpError> {
    let mut flat = Vec::new();
    let mut at = 0;
    // Streams may end with a few bytes of padding.
    while at + 4 <= data.len() {
        let head = u32_at(data, at);
        at += 4;
        let mut size = (head >> 20) as usize;
        if size == 0xFFF {
            size = u32_at(data, at) as usize;
            at += 4;
        }
        let end = at.checked_add(size).filter(|end| *end <= data.len());
        let end = end.ok_or(HwpError::Malformed("a record is cut off"))?;
        let level = head >> 10 & 0x3FF;
        if level > MAX_LEVEL {
            return Err(HwpError::Malformed("records are nested too deeply"));
        }
        // Tags below are not for documents.
        if let Some(tag) = (head & 0x3FF).checked_sub(16) {
            flat.push((level, tag, &data[at..end]));
        }
        at = end;
    }
    Ok(tree(&mut flat.into_iter().peekable(), 0))
}

type Flat<'a> = std::iter::Peekable<std::vec::IntoIter<(u32, u32, &'a [u8])>>;

fn tree<'a>(flat: &mut Flat<'a>, level: u32) -> Vec<Record<'a>> {
    let mut out = Vec::new();
    while let Some((own, tag, data)) = flat.next_if(|(l, ..)| *l >= level) {
        let children = tree(flat, own + 1);
        out.push(Record {
            tag,
            data,
            children,
        });
    }
    out
}

pub fn u8_at(data: &[u8], at: usize) -> u8 {
    data.get(at).copied().unwrap_or(0)
}

pub fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([u8_at(data, at), u8_at(data, at + 1)])
}

pub fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from(u16_at(data, at)) | u32::from(u16_at(data, at + 2)) << 16
}

pub fn i32_at(data: &[u8], at: usize) -> i32 {
    u32_at(data, at) as i32
}

pub fn units(data: &[u8]) -> Vec<u16> {
    let (pairs, _) = data.as_chunks::<2>();
    pairs.iter().map(|p| u16::from_le_bytes(*p)).collect()
}

/// A text with its length before it. Moves `at` behind it.
pub fn text_at(data: &[u8], at: &mut usize) -> String {
    let start = *at + 2;
    let end = start + usize::from(u16_at(data, *at)) * 2;
    *at = end;
    let text = data.get(start..end.min(data.len())).unwrap_or_default();
    String::from_utf16_lossy(&units(text))
}

/// Text as it stands in XML, without characters that XML cannot store.
pub fn escaped(text: &str) -> String {
    let is_kept = |c: &char| !matches!(c, '\0'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}');
    let text: String = text.chars().filter(is_kept).collect();
    escape(text.as_str()).into_owned()
}

/// `true` as HWPX writes it.
pub fn flag(value: u32, bit: u32) -> u32 {
    value >> bit & 1
}
