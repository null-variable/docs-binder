//! Draws a page of a DOCX file: `page <file.docx> <out.png> [page] [dpi]`. Pages count from 1.

use std::{env, error::Error, fs, time::Instant};

use codec_docx::Docx;
use layout::{fonts::Fonts, pages::pages};
use raster::{CpuRasterizer, size};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [input, output, rest @ ..] = &args[..] else {
        return Err("usage: page <file.docx> <out.png> [page] [dpi]".into());
    };
    let number: usize = rest.first().map_or(Ok(1), |v| v.parse())?;
    let dpi: f32 = rest.get(1).map_or(Ok(96.), |v| v.parse())?;

    let file = Docx::open(fs::read(input)?)?;
    let start = Instant::now();
    let mut fonts = Fonts::system();
    let fonts_read = start.elapsed();
    let start = Instant::now();
    let pages = pages(file.document(), &mut fonts, &mut Default::default());
    let laid_out = start.elapsed();
    let page = number.checked_sub(1).and_then(|i| pages.get(i));
    let page = page.ok_or_else(|| format!("the document has {} pages", pages.len()))?;
    let start = Instant::now();
    let pixmap = CpuRasterizer::default().area(page, &fonts, dpi, (0, 0), size(page, dpi));
    let drawn = start.elapsed();
    fs::write(output, pixmap.encode_png()?)?;
    println!(
        "{} pages; fonts {fonts_read:?}, layout {laid_out:?}, drawing {drawn:?}",
        pages.len()
    );
    Ok(())
}
