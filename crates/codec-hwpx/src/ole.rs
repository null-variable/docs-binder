//! The picture that an embedded object keeps for programs that cannot open it.

use std::io::{Cursor, Read};

const SIGNATURE: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
/// Longest picture that is read.
const MAX_PICTURE: u64 = 128 << 20;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    let bytes = data.get(at..)?.first_chunk()?;
    Some(u16::from_le_bytes(*bytes))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..)?.first_chunk()?;
    Some(u32::from_le_bytes(*bytes))
}

/// Returns the picture as a BMP file.
pub fn preview(object: &[u8]) -> Option<Vec<u8>> {
    // Hangul writes the length of the file before it.
    let sized = object.get(4..).filter(|o| o.starts_with(SIGNATURE));
    let mut file = cfb::CompoundFile::open(Cursor::new(sized.unwrap_or(object))).ok()?;
    let mut data = Vec::new();
    let stream = file.open_stream("/\u{2}OlePres000").ok()?;
    stream.take(MAX_PICTURE).read_to_end(&mut data).ok()?;
    // A standard format, which is a metafile.
    if (u32_at(&data, 0)?, u32_at(&data, 4)?) != (u32::MAX, 3) {
        return None;
    }
    let device = usize::try_from(u32_at(&data, 8)?).ok()?;
    bitmap(data.get(device.checked_add(36)?..)?)
}

/// The bitmap that a metafile consists of.
// shortcut: metafiles that draw lines or text stay blank, play them when a document has one
fn bitmap(metafile: &[u8]) -> Option<Vec<u8>> {
    let mut at = usize::from(u16_at(metafile, 2)?) * 2;
    let mut found = None;
    loop {
        let size = usize::try_from(u32_at(metafile, at)?).ok()?;
        let end = at.checked_add(size.checked_mul(2)?)?;
        let record = metafile.get(at..end).filter(|r| r.len() >= 6)?;
        match u16_at(record, 4)? {
            0 => break,
            // A mask comes before the bitmap it belongs to.
            0x0B41 => found = record.get(26..),
            0x0F43 => found = record.get(28..),
            // Settings, comments, and saving and restoring them.
            0x0103 | 0x0107 | 0x020B | 0x020C | 0x001E | 0x0127 | 0x0626 => {}
            _ => return None,
        }
        at = end;
    }
    let found = found?;
    let (header, bits, packing) = (u32_at(found, 0)?, u16_at(found, 14)?, u32_at(found, 16)?);
    if header != 40 || packing != 0 {
        return None;
    }
    let colors = match (u32_at(found, 32)?, bits) {
        (0, 1..=8) => 1 << bits,
        (count, _) => count.min(256),
    };
    let size = u32::try_from(found.len()).ok()?.checked_add(14)?;
    let mut out = b"BM".to_vec();
    for value in [size, 0, 14 + header + 4 * colors] {
        out.extend(value.to_le_bytes());
    }
    out.extend(found);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn record(kind: u16, content: &[u8]) -> Vec<u8> {
        let size = (6 + content.len() as u32) / 2;
        [&size.to_le_bytes()[..], &kind.to_le_bytes(), content].concat()
    }

    /// An object whose metafile has these records.
    fn object(records: &[Vec<u8>]) -> Vec<u8> {
        let numbers = [u32::MAX, 3, 4, 1, u32::MAX, 2, 0, 100, 100, 0];
        let mut data: Vec<u8> = numbers.iter().flat_map(|n| n.to_le_bytes()).collect();
        data.extend([1, 0, 9, 0]);
        data.extend([0; 14]);
        data.extend(records.concat());
        data.extend(record(0, &[]));
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        let mut stream = file.create_stream("/\u{2}OlePres000").unwrap();
        stream.write_all(&data).unwrap();
        drop(stream);
        [vec![0; 4], file.into_inner().into_inner()].concat()
    }

    #[test]
    fn finds_the_bitmap_of_an_object() {
        let mut dib: Vec<u8> = [40u32, 1, 1, 1 | 8 << 16, 0, 0, 0, 0, 0, 0]
            .iter()
            .flat_map(|n| n.to_le_bytes())
            .collect();
        dib.extend([7; 4 * 256 + 4]);
        let drawn = record(0x0B41, &[&[0; 20][..], &dib].concat());
        let mode = record(0x0103, &[8, 0]);
        let whole = object(&[mode.clone(), drawn.clone()]);
        let bmp = preview(&whole).unwrap();
        assert_eq!((&bmp[..2], &bmp[14..]), (&b"BM"[..], &dib[..]));
        assert_eq!(u32_at(&bmp, 10), Some(14 + 40 + 1024));
        assert_eq!(preview(&whole[4..]), Some(bmp));

        // A line on it would be missing.
        assert_eq!(preview(&object(&[drawn, record(0x0213, &[0; 4])])), None);
        assert_eq!(preview(&object(&[mode])), None);
        assert_eq!(preview(b"data"), None);
        for end in (0..whole.len()).step_by(7) {
            preview(&whole[..end]);
        }
    }
}
