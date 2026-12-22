//! Times opening PDF files and drawing their first page:
//! `cargo run --release -p codec-pdf --example first_page <file.pdf>...`

use std::{env, error::Error, fs, time::Instant};

use codec_pdf::Pdf;

const DPI: f32 = 192.;

fn main() -> Result<(), Box<dyn Error>> {
    for path in env::args().skip(1) {
        let start = Instant::now();
        let pdf = Pdf::open(fs::read(&path)?)?;
        let opened = start.elapsed();
        let (width, height) = pdf.pixels(0, DPI);
        pdf.tile(0, DPI, (0, 0), width.max(height))?;
        println!(
            "{path}: {} pages, opened in {opened:.2?}, first page after {:.2?}",
            pdf.sizes().len(),
            start.elapsed()
        );
    }
    Ok(())
}
