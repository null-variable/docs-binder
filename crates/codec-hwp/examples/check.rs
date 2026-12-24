//! Opens HWP files by way of HWPX and tells what arrived: `check <file.hwp>...`.
//! With `HWPX_OUT=<folder>` it also keeps the HWPX files.

use std::{env, error::Error, fs, path::Path};

use codec_hwpx::Hwpx;
use model::Op;

fn check(path: &str) -> Result<String, Box<dyn Error>> {
    let converted = codec_hwp::to_hwpx(&fs::read(path)?)?;
    if let Some(folder) = env::var_os("HWPX_OUT") {
        let name = Path::new(path).with_extension("hwpx");
        let name = name.file_name().ok_or("no file name")?;
        fs::write(Path::new(&folder).join(name), &converted.hwpx)?;
    }
    let file = Hwpx::open(converted.hwpx)?;
    let mut document = file.document().clone();
    let nodes: Vec<_> = document.paragraphs().iter().map(|p| p.id).collect();
    let texts = document.paragraphs().into_iter().map(|p| p.text());
    let letters: usize = texts.map(|t| t.chars().count()).sum();
    let images = document.styles.images.len();
    for node in &nodes {
        document.apply(Op::ReplaceText {
            node: *node,
            range: 0..0,
            text: "가 <b>\t".into(),
        })?;
    }
    let saved = Hwpx::open(file.save(&document)?)?;
    let texts =
        |d: &model::Document| -> Vec<String> { d.paragraphs().iter().map(|p| p.text()).collect() };
    if texts(saved.document()) != texts(&document) {
        return Err("the saved text differs".into());
    }
    Ok(format!(
        "{} paragraphs, {letters} letters, {images} images, {} left out",
        nodes.len(),
        converted.left_out
    ))
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut failed = 0;
    for path in env::args().skip(1) {
        match check(&path) {
            Ok(found) => println!("{path}: {found}"),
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
