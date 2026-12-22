//! Draws the top left of the first sheet and times tiles all over it:
//! `grid <file.xlsx> <out.png> [dpi]`.

use std::{
    env,
    error::Error,
    fs,
    time::{Duration, Instant},
};

use layout::{TWIP, fonts::Fonts, grid::area};
use raster::{CpuRasterizer, TILE};

const TILES: u64 = 5_000;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [input, output, rest @ ..] = &args[..] else {
        return Err("usage: grid <file.xlsx> <out.png> [dpi]".into());
    };
    let dpi: f32 = rest.first().map_or(Ok(192.), |v| v.parse())?;
    let book = codec_xlsx::read(fs::read(input)?)?;
    let sheet = book.sheets.first().ok_or("the workbook has no sheets")?;
    let mut fonts = Fonts::system();
    let mut rasterizer = CpuRasterizer::default();
    let units = |pixels: u32| (pixels as f32 * 7200. / dpi).ceil() as i32;

    let (width, height) = (1600, 900);
    let page = area(
        &book,
        sheet,
        (0, 0),
        (units(width), units(height)),
        &mut fonts,
    );
    let pixmap = rasterizer.area(&page, &fonts, dpi, (0, 0), (width, height));
    fs::write(output, pixmap.encode_png()?)?;

    let side = units(TILE) as u64;
    let (rows, columns) = sheet.size();
    let across = (sheet.columns.start(columns) * TWIP as u64 / side).max(1);
    let down = (sheet.rows.start(rows) * TWIP as u64 / side).max(1);
    let mut times: Vec<Duration> = Vec::new();
    for i in 0..TILES {
        let origin = (i % across * side, i * down / TILES * side);
        let start = Instant::now();
        let page = area(&book, sheet, origin, (side as i32, side as i32), &mut fonts);
        std::hint::black_box(rasterizer.area(&page, &fonts, dpi, (0, 0), (TILE, TILE)));
        times.push(start.elapsed());
    }
    times.sort();
    let count = times.len();
    println!(
        "{count} tiles at {dpi} dpi, layout and drawing: median {:?}, 99% {:?}, worst {:?}",
        times[count / 2],
        times[count * 99 / 100],
        times[count - 1],
    );
    Ok(())
}
