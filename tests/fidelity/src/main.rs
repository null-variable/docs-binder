//! Compares how DOCX files are drawn with PDF files made by the original app:
//! `fidelity <folder> [least SSIM]`. `name.docx` is compared with `name.pdf` next to it.
//! Fails when a file cannot be compared, has another number of pages or a page below the least SSIM.

use std::{
    collections::HashMap,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use codec_docx::Docx;
use codec_pdf::{Character, Pdf};
use image_compare::{
    Algorithm, gray_similarity_structure,
    prelude::{GrayImage, Luma},
};
use layout::{
    fonts::Fonts,
    pages::{Item, Page, pages},
};
use model::{Document, NodeId};
use raster::{CpuRasterizer, size};
use similar::{Algorithm as Diff, DiffOp, capture_diff_slices};

const DPI: f32 = 96.;
/// Layout units per point.
const POINT: f32 = 100.;

/// Part of a line without spaces, with its start on the baseline in points.
#[derive(Debug, Clone, PartialEq)]
struct Word {
    text: String,
    x: f32,
    y: f32,
}

struct Score {
    ssim: f64,
    /// Share of the words of both pages that are the same and in the same order.
    same: f32,
    /// Furthest distance between two of these words, across and down, in points.
    across: f32,
    down: f32,
    /// Whether the page starts and ends with the same words.
    ends_match: bool,
}

fn drawn_words(page: &Page, texts: &HashMap<NodeId, String>) -> Vec<Word> {
    let mut words = Vec::new();
    for item in &page.items {
        let Item::Line { node, x, y, line } = item else {
            continue;
        };
        if let (false, Some(run)) = (line.label.trim().is_empty(), line.runs.first()) {
            words.push(Word {
                text: line.label.trim().to_owned(),
                x: (x + run.x) as f32 / POINT,
                y: (y + line.baseline) as f32 / POINT,
            });
        }
        let text = &texts[node][line.range.clone()];
        // An object has no text in a PDF.
        let is_gap = |c: char| c.is_whitespace() || c == '\u{FFFC}';
        let rise = |at: usize| {
            let mut runs = line.runs.iter();
            let run = runs.find(|run| run.glyphs.iter().any(|g| g.at == at));
            run.map_or(0, |run| run.rise)
        };
        let mut start = 0;
        for word in text.split(is_gap) {
            if !word.is_empty() {
                words.push(Word {
                    text: word.to_owned(),
                    x: (x + line.x(line.range.start + start)) as f32 / POINT,
                    y: (y + line.baseline - rise(line.range.start + start)) as f32 / POINT,
                });
            }
            let end = start + word.len();
            start = end + text[end..].chars().next().map_or(0, char::len_utf8);
        }
    }
    words
}

/// PDF files need not have spaces, so words also end where the place jumps.
fn printed_words(characters: &[Character]) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    let mut last: Option<&Character> = None;
    for (i, c) in characters.iter().enumerate() {
        // Dots in a row fill a tab.
        let is_dot = |i: usize| characters.get(i).is_some_and(|c| c.value == '.');
        if is_dot(i) && (is_dot(i + 1) || i > 0 && is_dot(i - 1)) {
            last = None;
            continue;
        }
        // pdfium adds line breaks even within a line. Real ones show as a jump.
        if c.value.is_control() {
            continue;
        }
        if c.value.is_whitespace() {
            last = None;
            continue;
        }
        let (x, y) = c.origin;
        let goes_on = last.is_some_and(|l| {
            let height = l.area.bottom - l.area.top;
            (l.origin.1 - y).abs() < 1. && (x - l.area.right).abs() < height / 2.
        });
        match words.last_mut() {
            Some(word) if goes_on => word.text.push(c.value),
            _ => words.push(Word {
                text: c.value.into(),
                x,
                y,
            }),
        }
        last = Some(c);
    }
    words
}

/// Share of the same words, and how far apart they are at most.
fn compare_words(ours: &[Word], theirs: &[Word]) -> (f32, f32, f32) {
    let text = |words: &[Word]| -> Vec<String> { words.iter().map(|w| w.text.clone()).collect() };
    let (mut same, mut across, mut down) = (0, 0f32, 0f32);
    for op in capture_diff_slices(Diff::Myers, &text(ours), &text(theirs)) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            same += len;
            for (a, b) in ours[old_index..][..len].iter().zip(&theirs[new_index..]) {
                across = across.max((a.x - b.x).abs());
                down = down.max((a.y - b.y).abs());
            }
        }
    }
    let all = ours.len() + theirs.len();
    let share = if all == 0 {
        1.
    } else {
        2. * same as f32 / all as f32
    };
    (share, across, down)
}

fn compare_page(
    page: &Page,
    texts: &HashMap<NodeId, String>,
    fonts: &Fonts,
    rasterizer: &mut CpuRasterizer,
    pdf: &Pdf,
    index: usize,
) -> Result<Score, Box<dyn Error>> {
    let (ours, theirs) = (size(page, DPI), pdf.pixels(index, DPI));
    let drawn = rasterizer.area(page, fonts, DPI, (0, 0), ours);
    let side = theirs.0.max(theirs.1);
    let printed = pdf.tile(index, DPI, (0, 0), side)?;

    // What lies beyond the smaller page counts as white.
    let (width, height) = (ours.0.max(theirs.0), ours.1.max(theirs.1));
    let gray = |r: u8, g: u8, b: u8| {
        Luma([((u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000) as u8])
    };
    let ours = GrayImage::from_fn(width, height, |x, y| {
        drawn
            .pixel(x, y)
            .map_or(Luma([255]), |p| gray(p.red(), p.green(), p.blue()))
    });
    let theirs = GrayImage::from_fn(width, height, |x, y| {
        if x >= theirs.0 || y >= theirs.1 {
            return Luma([255]);
        }
        let at = (y as usize * side as usize + x as usize) * 4;
        gray(printed[at + 2], printed[at + 1], printed[at])
    });
    let ssim = gray_similarity_structure(&Algorithm::MSSIMSimple, &ours, &theirs)?.score;

    let ours = drawn_words(page, texts);
    let theirs = printed_words(&pdf.text(index)?.characters);
    let (same, across, down) = compare_words(&ours, &theirs);
    let text = |word: Option<&Word>| word.map(|w| w.text.clone());
    Ok(Score {
        ssim,
        same,
        across,
        down,
        ends_match: text(ours.first()) == text(theirs.first())
            && text(ours.last()) == text(theirs.last()),
    })
}

/// Whether the file is close enough to its reference.
fn compare(file: &Path, least: f64, fonts: &mut Fonts) -> Result<bool, Box<dyn Error>> {
    let docx = Docx::open(fs::read(file)?)?;
    let document: &Document = docx.document();
    let pdf = Pdf::open(fs::read(file.with_extension("pdf"))?)?;
    let texts = document.paragraphs().into_iter();
    let texts = texts.map(|p| (p.id, p.text())).collect();
    let pages = pages(document, fonts, &mut Default::default());
    let mut rasterizer = CpuRasterizer::default();

    let name = file.file_stem().unwrap_or_default().to_string_lossy();
    let count = pdf.sizes().len();
    let mut is_close = pages.len() == count;
    println!("{name}: {} pages, reference {count}", pages.len());
    for (i, page) in pages.iter().take(count).enumerate() {
        let score = compare_page(page, &texts, fonts, &mut rasterizer, &pdf, i)?;
        is_close &= score.ssim >= least;
        println!(
            "  {:>3}  SSIM {:.4}  words {:>5.1}%  off by {:.2} across, {:.2} down (pt){}",
            i + 1,
            score.ssim,
            score.same * 100.,
            score.across,
            score.down,
            if score.ends_match {
                ""
            } else {
                "  starts or ends differently"
            }
        );
    }
    Ok(is_close)
}

fn main() -> Result<ExitCode, Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [folder, rest @ ..] = &args[..] else {
        return Err("usage: fidelity <folder> [least SSIM]".into());
    };
    let least: f64 = rest.first().map_or(Ok(0.), |v| v.parse())?;
    let mut files: Vec<PathBuf> = fs::read_dir(folder)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    files.retain(|f| f.extension().is_some_and(|e| e == "docx"));
    files.sort();
    if files.is_empty() {
        return Err(format!("no DOCX files in {folder}").into());
    }

    let mut fonts = Fonts::system();
    let mut failed = 0;
    for file in &files {
        match compare(file, least, &mut fonts) {
            Ok(true) => {}
            Ok(false) => failed += 1,
            Err(error) => {
                println!("{}: {error}", file.display());
                failed += 1;
            }
        }
    }
    println!("{} files, {failed} failed", files.len());
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use codec_pdf::Area;

    use super::*;

    #[test]
    fn words_are_matched_around_missing_ones() {
        // "ab" and "cd" have no space between them, only a jump. The line break has no width.
        // The dots after them fill a tab.
        let characters = [('a', 0.), ('\r', 5.), ('b', 5.), ('c', 40.), ('d', 45.)];
        let characters: Vec<Character> = [&characters[..], &[('.', 50.), ('.', 55.)]]
            .concat()
            .into_iter()
            .map(|(value, x)| Character {
                value,
                area: Area {
                    left: x,
                    top: 0.,
                    right: x + 5.,
                    bottom: 10.,
                },
                origin: (x, 8.),
            })
            .collect();
        let theirs = printed_words(&characters);
        let word = |text: &str, x, y| Word {
            text: text.into(),
            x,
            y,
        };
        assert_eq!(theirs, [word("ab", 0., 8.), word("cd", 40., 8.)]);

        let ours = [word("1.", 0., 8.), word("ab", 1., 8.), word("cd", 40., 11.)];
        assert_eq!(compare_words(&ours, &theirs), (0.8, 1., 3.));
    }
}
