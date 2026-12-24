//! Draws laid out pages into tiles of pixels.
//!
//! Pages are drawn on the CPU: on an Apple M4 a whole page of text at 192 dpi takes 1.4 ms at
//! the median, and 1.8 ms with `vello` 0.12.1 on the GPU.

pub mod cache;

use std::{collections::HashMap, ops::Range};

use layout::{
    GlyphRun,
    fonts::{FaceId, Fonts},
    pages::{Item, Page},
};
use swash::{
    CacheKey, FontRef,
    scale::{Render, ScaleContext, Source, StrikeWith, image::Content, image::Image},
    zeno::{self, Angle, Vector},
};
pub use tiny_skia::Pixmap;
use tiny_skia::{Color, Paint, Rect, Transform};

/// Width and height of a tile in pixels.
pub const TILE: u32 = 256;
/// Layout units per inch.
const INCH: f32 = 7200.;
/// Positions within a pixel at which glyphs are drawn.
const STEPS: f32 = 4.;
/// Glyph images kept before starting over.
// shortcut: counts images instead of bytes, count bytes when memory is budgeted
const MAX_GLYPHS: usize = 20_000;

/// Draws one tile of a page. `column` and `row` count tiles from the top left corner.
pub trait TileRasterizer {
    fn tile(&mut self, page: &Page, fonts: &Fonts, dpi: f32, column: u32, row: u32) -> Pixmap;
}

#[derive(PartialEq, Eq, Hash)]
struct GlyphKey {
    face: FaceId,
    id: u16,
    /// Bits of the size in pixels.
    size: u32,
    step: u8,
    embolden: bool,
    slant: bool,
    stretch: u32,
}

#[derive(Default)]
pub struct CpuRasterizer {
    context: ScaleContext,
    /// Where each face starts in its file, and its key in `context`.
    faces: HashMap<FaceId, Option<(u32, CacheKey)>>,
    glyphs: HashMap<GlyphKey, Option<Image>>,
}

impl TileRasterizer for CpuRasterizer {
    fn tile(&mut self, page: &Page, fonts: &Fonts, dpi: f32, column: u32, row: u32) -> Pixmap {
        let (x, y) = ((column * TILE) as i32, (row * TILE) as i32);
        self.area(page, fonts, dpi, (x, y), (TILE, TILE))
    }
}

/// Size of a page in pixels.
pub fn size(page: &Page, dpi: f32) -> (u32, u32) {
    let pixels = |v: i32| (v as f32 * dpi / INCH).ceil().max(1.) as u32;
    (pixels(page.width), pixels(page.height))
}

impl CpuRasterizer {
    /// Draws the part of a page that starts at `origin`, both in pixels.
    ///
    /// # Panics
    /// When a side of `size` is 0 or the area does not fit in memory.
    pub fn area(
        &mut self,
        page: &Page,
        fonts: &Fonts,
        dpi: f32,
        origin: (i32, i32),
        size: (u32, u32),
    ) -> Pixmap {
        let mut target = Target {
            pixmap: Pixmap::new(size.0, size.1).expect("the area has a valid size"),
            origin,
            scale: dpi / INCH,
            clip: (0, 0, size.0 as i32, size.1 as i32),
        };
        target.pixmap.fill(Color::WHITE);
        let rows = origin.1 as f32..origin.1 as f32 + size.1 as f32;
        for item in &page.items {
            match item {
                Item::Rule {
                    x,
                    y,
                    width,
                    height,
                    color,
                } => target.rect(*x..x + width, *y..y + height, *color),
                Item::Box {
                    x,
                    y,
                    width,
                    height,
                    lines,
                } => {
                    let whole = target.clip;
                    target.clip = target.pixels(*x..x + width, *y..y + height);
                    for (dx, dy, line) in lines {
                        for run in &line.runs {
                            self.run(&mut target, fonts, run, x + dx, y + dy + line.baseline);
                        }
                    }
                    target.clip = whole;
                }
                Item::Line { x, y, line, .. } => {
                    // Glyphs may reach out of their line, by less than its height or their size.
                    let tallest = line.runs.iter().map(|r| r.size).max().unwrap_or(0);
                    let slack = line.height.max(tallest);
                    let top = (y - slack) as f32 * target.scale;
                    let bottom = (y + line.height + slack) as f32 * target.scale;
                    if bottom < rows.start || top > rows.end {
                        continue;
                    }
                    for run in &line.runs {
                        self.run(&mut target, fonts, run, *x, y + line.baseline);
                    }
                }
            }
        }
        target.pixmap
    }

    fn run(&mut self, target: &mut Target, fonts: &Fonts, run: &GlyphRun, x: i32, baseline: i32) {
        let ink = x + run.x..x + run.x + run.width;
        let baseline = baseline - run.rise;
        // shortcut: lines have a common place and weight, read them from the font when it matters
        let thickness = run.size / 18;
        let mut rule = |y: i32| target.rect(ink.clone(), y..y + thickness, run.color);
        if run.underline {
            rule(baseline + run.size / 10);
        }
        if run.strike {
            rule(baseline - run.size * 3 / 10);
        }
        // shortcut: images, other objects and text without any font stay blank, draw them when objects are read
        let Some(face) = run.face else {
            return;
        };
        let size = run.size as f32 * target.scale;
        for glyph in &run.glyphs {
            let Ok(id) = u16::try_from(glyph.id) else {
                continue;
            };
            let left = (x + glyph.x) as f32 * target.scale;
            let step = ((left - left.floor()) * STEPS) as u8;
            let y = ((baseline - glyph.y) as f32 * target.scale).round() as i32;
            let key = GlyphKey {
                face,
                id,
                size: size.to_bits(),
                step,
                embolden: run.embolden,
                slant: run.slant,
                stretch: run.stretch,
            };
            if let Some(image) = self.glyph(fonts, key) {
                target.glyph(image, left.floor() as i32, y, run.color);
            }
        }
    }

    fn glyph(&mut self, fonts: &Fonts, key: GlyphKey) -> Option<&Image> {
        if self.glyphs.len() >= MAX_GLYPHS && !self.glyphs.contains_key(&key) {
            self.glyphs.clear();
        }
        let face = fonts.face(key.face);
        let found = *self.faces.entry(key.face).or_insert_with(|| {
            let font = FontRef::from_index(&face.data, face.index as usize)?;
            Some((font.offset, font.key))
        });
        let (offset, cache) = found?;
        let context = &mut self.context;
        let image = self.glyphs.entry(key);
        let image = image.or_insert_with_key(|key| {
            let font = FontRef {
                data: &face.data,
                offset,
                key: cache,
            };
            let size = f32::from_bits(key.size);
            let mut scaler = context.builder(font).size(size).build();
            Render::new(&[
                Source::ColorOutline(0),
                Source::ColorBitmap(StrikeWith::BestFit),
                Source::Outline,
            ])
            .embolden(if key.embolden { size / 40. } else { 0. })
            .transform((key.slant || key.stretch != 100).then(|| {
                let slant = if key.slant { 12. } else { 0. };
                zeno::Transform::skew(Angle::from_degrees(slant), Angle::from_degrees(0.))
                    .then_scale(key.stretch as f32 / 100., 1.)
            }))
            .offset(Vector::new(f32::from(key.step) / STEPS, 0.))
            .render(&mut scaler, key.id)
        });
        image.as_ref()
    }
}

struct Target {
    pixmap: Pixmap,
    /// Pixel of the page in the top left corner.
    origin: (i32, i32),
    /// Pixels per layout unit.
    scale: f32,
    /// Left, top, right and bottom of what may be drawn on, in pixels of the pixmap.
    clip: (i32, i32, i32, i32),
}

impl Target {
    /// The whole pixels of an area, at least one each way, that may be drawn on.
    fn pixels(&self, x: Range<i32>, y: Range<i32>) -> (i32, i32, i32, i32) {
        let pixels = |range: Range<i32>, origin: i32| {
            let start = (range.start as f32 * self.scale).round() as i32;
            let end = (range.end as f32 * self.scale).round() as i32;
            (start - origin, end.max(start + 1) - origin)
        };
        let (left, right) = pixels(x, self.origin.0);
        let (top, bottom) = pixels(y, self.origin.1);
        let clip = self.clip;
        (
            left.max(clip.0),
            top.max(clip.1),
            right.min(clip.2),
            bottom.min(clip.3),
        )
    }

    /// Fills whole pixels, so that thin lines stay sharp.
    fn rect(&mut self, x: Range<i32>, y: Range<i32>, color: u32) {
        let (left, top, right, bottom) = self.pixels(x, y);
        if left >= right || top >= bottom {
            return;
        }
        let sides = [left, top, right, bottom].map(|v| v as f32);
        let Some(rect) = Rect::from_ltrb(sides[0], sides[1], sides[2], sides[3]) else {
            return;
        };
        let [_, r, g, b] = color.to_be_bytes();
        let mut paint = Paint {
            anti_alias: false,
            ..Paint::default()
        };
        paint.set_color_rgba8(r, g, b, 255);
        self.pixmap
            .fill_rect(rect, &paint, Transform::identity(), None);
    }

    fn glyph(&mut self, image: &Image, x: i32, baseline: i32, color: u32) {
        let width = self.pixmap.width() as i32;
        let clip = self.clip;
        let left = x + image.placement.left - self.origin.0;
        let top = baseline - image.placement.top - self.origin.1;
        let [_, r, g, b] = color.to_be_bytes();
        let columns = image.placement.width as i32;
        let data = self.pixmap.data_mut();
        for row in (clip.1 - top).max(0)..(image.placement.height as i32).min(clip.3 - top) {
            for column in (clip.0 - left).max(0)..columns.min(clip.2 - left) {
                let from = (row * columns + column) as usize;
                let (source, alpha) = match image.content {
                    Content::Mask => ([r, g, b], image.data[from]),
                    Content::Color | Content::SubpixelMask => {
                        let p = &image.data[from * 4..][..4];
                        ([p[0], p[1], p[2]], p[3])
                    }
                };
                let to = (((top + row) * width + left + column) * 4) as usize;
                // The page is opaque, so only the colors are mixed.
                for (pixel, source) in data[to..to + 3].iter_mut().zip(source) {
                    let alpha = u32::from(alpha);
                    let mixed = u32::from(source) * alpha + u32::from(*pixel) * (255 - alpha);
                    *pixel = ((mixed + 127) / 255) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use model::{
        Block, CharFormat, Document, Inline, NodeId, Paragraph, ParagraphFormat, RunFormat, Styles,
    };

    #[test]
    fn tiles_join_into_the_page() {
        let changes = CharFormat {
            half_points: Some(96),
            color: Some(0xc00000),
            underline: Some(true),
            ..CharFormat::default()
        };
        let paragraph = Paragraph {
            id: NodeId(1),
            style: None,
            inlines: vec![Inline::Text {
                text: "Tiles 타일 ".repeat(20),
                format: RunFormat {
                    source: None,
                    changes,
                },
            }],
            source: 0..0,
            parent: 0,
            ends_section: false,
            format: ParagraphFormat::default(),
        };
        let document = Document {
            version: 0,
            blocks: vec![Arc::new(Block::Paragraph(paragraph))],
            styles: Arc::new(Styles::default()),
        };
        let mut fonts = Fonts::system();
        let pages = layout::pages::pages(&document, &mut fonts, &mut Default::default());
        let mut rasterizer = CpuRasterizer::default();
        let whole = rasterizer.area(&pages[0], &fonts, 96., (0, 0), (2 * TILE, 2 * TILE));
        let red = |p: &Pixmap| p.data().chunks(4).filter(|p| p[..3] == [192, 0, 0]).count();
        assert!(red(&whole) > 0);
        for (column, row) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            let tile = rasterizer.tile(&pages[0], &fonts, 96., column, row);
            for y in 0..TILE {
                for x in 0..TILE {
                    let expected = whole.pixel(column * TILE + x, row * TILE + y);
                    assert_eq!(tile.pixel(x, y), expected, "{column} {row} {x} {y}");
                }
            }
        }
    }

    #[test]
    fn thin_rules_stay_visible() {
        let rule = Item::Rule {
            x: 7200,
            y: 7200,
            width: 7200,
            height: 1,
            color: 0,
        };
        let page = Page {
            width: 21600,
            height: 14400,
            items: vec![rule],
        };
        assert_eq!(size(&page, 10.), (30, 20));
        let fonts = Fonts::new(fontdb::Database::new());
        let pixmap = CpuRasterizer::default().area(&page, &fonts, 10., (0, 0), (30, 20));
        let dark = |x, y| pixmap.pixel(x, y).is_some_and(|p| p.red() == 0);
        let found: Vec<_> = (0..20)
            .flat_map(|y| (0..30).map(move |x| (x, y)))
            .filter(|(x, y)| dark(*x, *y))
            .collect();
        assert_eq!(found, (10..20).map(|x| (x, 10)).collect::<Vec<_>>());
    }
}
