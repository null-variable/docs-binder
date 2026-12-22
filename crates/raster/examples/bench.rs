//! Times tiles of a 1,000-page document: `cargo run --release -p raster --example bench [dpi]`.

use std::{
    env,
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};

use layout::{
    fonts::Fonts,
    pages::{Cache, pages},
};
use model::{Block, Document, Inline, NodeId, Paragraph, ParagraphFormat, RunFormat, Styles};
use raster::{CpuRasterizer, TILE, TileRasterizer, size};

const PAGES: usize = 1000;

fn main() -> Result<(), Box<dyn Error>> {
    // Twice the usual 96 dpi, as on a high-resolution display.
    let dpi: f32 = env::args().nth(1).map_or(Ok(192.), |v| v.parse())?;
    let text = "다람쥐 헌 쳇바퀴에 타고파. The quick brown fox jumps over the lazy dog. ";
    let block = |id: usize| {
        Arc::new(Block::Paragraph(Paragraph {
            id: NodeId(id as u64),
            style: None,
            inlines: vec![Inline::Text {
                text: format!("{id} {}", text.repeat(6)),
                format: RunFormat::default(),
            }],
            source: id..id,
            parent: 0,
            ends_section: false,
            format: ParagraphFormat::default(),
        }))
    };
    let mut document = Document {
        version: 0,
        blocks: (1..=PAGES * 16).map(block).collect(),
        styles: Arc::new(Styles::default()),
    };
    let mut fonts = Fonts::system();
    let mut cache = Cache::default();
    let start = Instant::now();
    let first = pages(&document, &mut fonts, &mut cache);
    println!("layout: {} pages in {:?}", first.len(), start.elapsed());
    if let Block::Paragraph(p) = Arc::make_mut(&mut document.blocks[0]) {
        p.inlines.clear();
    }
    let start = Instant::now();
    let pages = pages(&document, &mut fonts, &mut cache);
    println!("layout after an edit: {:?}", start.elapsed());
    if pages.len() < PAGES {
        return Err(format!("only {} pages, add more text", pages.len()).into());
    }

    let mut rasterizer = CpuRasterizer::default();
    let mut times: Vec<Duration> = Vec::new();
    let start = Instant::now();
    for page in &pages[..PAGES] {
        let (width, height) = size(page, dpi);
        for row in 0..height.div_ceil(TILE) {
            for column in 0..width.div_ceil(TILE) {
                let start = Instant::now();
                std::hint::black_box(rasterizer.tile(page, &fonts, dpi, column, row));
                times.push(start.elapsed());
            }
        }
    }
    let total = start.elapsed();
    let count = times.len();
    println!("first tile: {:?}", times[0]);
    times.sort();
    println!(
        "{count} tiles at {dpi} dpi on one thread in {total:?}: median {:?}, 99% {:?}, worst {:?}; {:?} per page",
        times[count / 2],
        times[count * 99 / 100],
        times[count - 1],
        total / PAGES as u32,
    );
    Ok(())
}
