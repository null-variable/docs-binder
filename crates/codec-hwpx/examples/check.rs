//! Opens HWPX files, edits every paragraph and compares what was saved: `check <file.hwpx>...`.

use std::{env, error::Error, fs};

use codec_hwpx::Hwpx;
use model::{Align, CharFormat, LineSpacing, Op, ParagraphFormat};

fn check(path: &str) -> Result<usize, Box<dyn Error>> {
    let bytes = fs::read(path)?;
    let file = Hwpx::open(bytes.clone())?;
    if file.save(file.document())? != bytes {
        return Err("saving without changes changed the file".into());
    }
    let mut document = file.document().clone();
    let nodes: Vec<_> = document.paragraphs().iter().map(|p| p.id).collect();
    for node in &nodes {
        document.apply(Op::ReplaceText {
            node: *node,
            range: 0..0,
            text: "가 <b>\t".into(),
        })?;
        document.apply(Op::Format {
            node: *node,
            range: 0..1,
            changes: CharFormat {
                bold: Some(true),
                latin_font: Some("New Latin".into()),
                east_asian_font: Some("새 글꼴".into()),
                ..CharFormat::default()
            },
        })?;
        document.apply(Op::FormatParagraph {
            node: *node,
            format: ParagraphFormat {
                align: Some(Align::Center),
                indent_left: Some(720),
                space_after: Some(240),
                line_spacing: Some(LineSpacing::Exactly(400)),
                ..ParagraphFormat::default()
            },
        })?;
    }
    let saved = Hwpx::open(file.save(&document)?)?;
    let texts =
        |d: &model::Document| -> Vec<String> { d.paragraphs().iter().map(|p| p.text()).collect() };
    if texts(saved.document()) != texts(&document) {
        return Err("the saved text differs".into());
    }
    let layouts = |d: &model::Document| -> Vec<ParagraphFormat> {
        let layouts = d.paragraphs().into_iter().map(|p| d.styles.layout(p));
        // The first line never hangs out further than the indent.
        let limited = layouts.map(|l| ParagraphFormat {
            first_line: l
                .first_line
                .map(|v| v.max(-(l.indent_left.unwrap_or(0) as i32))),
            ..l
        });
        limited.collect()
    };
    let (new, old) = (layouts(saved.document()), layouts(&document));
    if let Some((new, old)) = new.iter().zip(&old).find(|(new, old)| new != old) {
        return Err(format!("a saved paragraph format is {new:?}, not {old:?}").into());
    }
    Ok(nodes.len())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut failed = 0;
    for path in env::args().skip(1) {
        match check(&path) {
            Ok(count) => println!("{path}: {count} paragraphs"),
            Err(e) => {
                failed += 1;
                println!("{path}: FAILED: {e}");
            }
        }
    }
    match failed {
        0 => Ok(()),
        _ => Err(format!("{failed} files failed").into()),
    }
}
