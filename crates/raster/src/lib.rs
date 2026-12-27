//! Draws laid out pages into tiles of pixels.
//!
//! Pages are drawn on the CPU: on an Apple M4 a whole page of text at 192 dpi takes 1.4 ms at
//! the median, and 1.8 ms with `vello` 0.12.1 on the GPU.

pub mod cache;

use std::{collections::HashMap, io::Cursor, ops::Range, sync::Arc};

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
use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, IntSize, LinearGradient, Paint, Path,
    PathBuilder, Pattern, Point, Rect, SpreadMode, Stroke, StrokeDash, Transform,
};

/// Width and height of a tile in pixels.
pub const TILE: u32 = 256;
/// Layout units per inch.
const INCH: f32 = 7200.;
/// Positions within a pixel at which glyphs are drawn.
const STEPS: f32 = 4.;
/// Glyph images kept before starting over.
// shortcut: counts images instead of bytes, count bytes when memory is budgeted
const MAX_GLYPHS: usize = 20_000;
/// Bytes of scaled pictures kept before starting over.
const MAX_PICTURES: usize = 128 << 20;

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

#[derive(PartialEq, Eq, Hash)]
struct PictureKey {
    /// Where the file is in memory. The value keeps it there.
    data: usize,
    crop: [u32; 4],
    size: (u32, u32),
}

/// Whether the file is a picture of a kind that is drawn.
pub fn is_drawn(data: &[u8]) -> bool {
    image::guess_format(data).is_ok_and(|format| format.reading_enabled())
}

/// The colors of a gradient in a box, which is reflected at its center.
fn shade(
    gradient: &model::Gradient,
    (left, top): (f32, f32),
    (width, height): (f32, f32),
) -> Option<tiny_skia::Shader<'static>> {
    let part = |v: u32| v as f32 / 100.;
    let center = (part(gradient.center.0), part(gradient.center.1));
    // The direction in which the colors change, down at first.
    let (x, y) = (gradient.angle as f32).to_radians().sin_cos();
    let reach = width * center.0.max(1. - center.0) * x.abs()
        + height * center.1.max(1. - center.1) * y.abs();
    let from = (left + width * center.0, top + height * center.1);
    let last = gradient.colors.len().saturating_sub(1).max(1) as f32;
    let stops = gradient.colors.iter().enumerate().map(|(i, color)| {
        let [_, r, g, b] = color.to_be_bytes();
        GradientStop::new(i as f32 / last, Color::from_rgba8(r, g, b, 255))
    });
    LinearGradient::new(
        Point::from_xy(from.0, from.1),
        Point::from_xy(from.0 + reach * x, from.1 + reach * y),
        stops.collect(),
        SpreadMode::Reflect,
        Transform::identity(),
    )
}

/// The visible part of a picture, made smaller when it has more pixels than `size`.
fn picture(data: &[u8], crop: [u32; 4], size: (u32, u32)) -> Option<Pixmap> {
    // The reader refuses pictures that need more than 512 MiB.
    let reader = image::ImageReader::new(Cursor::new(data));
    let whole = reader.with_guessed_format().ok()?.decode().ok()?;
    let part = |start: u32, end: u32, whole: u32| {
        let at = |v: u32| (u64::from(whole) * u64::from(v.min(100_000)) / 100_000) as u32;
        let start = at(start);
        let length = whole.checked_sub(at(end))?.checked_sub(start)?;
        (length > 0).then_some((start, length))
    };
    let (x, width) = part(crop[0], crop[2], whole.width())?;
    let (y, height) = part(crop[1], crop[3], whole.height())?;
    let mut visible = whole.crop_imm(x, y, width, height).into_rgba8();
    for pixel in visible.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let mixed = |v: u8| ((u32::from(v) * u32::from(a) + 127) / 255) as u8;
        pixel.0 = [mixed(r), mixed(g), mixed(b), a];
    }
    let size = (size.0.min(width), size.1.min(height));
    if size != (width, height) {
        let filter = image::imageops::FilterType::Triangle;
        visible = image::imageops::resize(&visible, size.0, size.1, filter);
    }
    Pixmap::from_vec(visible.into_raw(), IntSize::from_wh(size.0, size.1)?)
}

#[derive(Default)]
pub struct CpuRasterizer {
    pictures: HashMap<PictureKey, (Arc<[u8]>, Option<Pixmap>)>,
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
        self.items(&mut target, fonts, &page.items, (0, 0));
        target.pixmap
    }

    /// Draws items that are placed from `(left, top)`.
    fn items(
        &mut self,
        target: &mut Target,
        fonts: &Fonts,
        items: &[Item],
        (left, top): (i32, i32),
    ) {
        let start = target.origin.1 as f32;
        let rows = start..start + target.pixmap.height() as f32;
        for item in items {
            match item {
                Item::Rule {
                    x,
                    y,
                    width,
                    height,
                    color,
                } => {
                    let (x, y) = (left + x, top + y);
                    target.rect(x..x + width, y..y + height, *color);
                }
                Item::Box {
                    x,
                    y,
                    width,
                    height,
                    lines,
                } => {
                    let (x, y) = (left + x, top + y);
                    let whole = target.clip(x..x + width, y..y + height);
                    for (dx, dy, line) in lines {
                        for run in &line.runs {
                            self.run(target, fonts, run, x + dx, y + dy + line.baseline);
                        }
                    }
                    target.clip = whole;
                }
                Item::Picture { x, y, image, text } => {
                    self.image(target, fonts, image, text, (left + x, top + y));
                }
                Item::Line { x, y, line, .. } => {
                    let (x, y) = (left + x, top + y);
                    // Glyphs may reach out of their line, by less than its height or their size.
                    let reach = |r: &GlyphRun| match &r.image {
                        Some(image) => layout::length(image.height),
                        None => r.size,
                    };
                    let tallest = line.runs.iter().map(reach).max().unwrap_or(0);
                    let slack = line.height.max(tallest);
                    let top = (y - slack) as f32 * target.scale;
                    let bottom = (y + line.height + slack) as f32 * target.scale;
                    if bottom < rows.start || top > rows.end {
                        continue;
                    }
                    for run in &line.runs {
                        self.run(target, fonts, run, x, y + line.baseline);
                    }
                }
            }
        }
    }

    /// Draws a picture or a shape with its text.
    fn image(
        &mut self,
        target: &mut Target,
        fonts: &Fonts,
        image: &model::Image,
        text: &[Item],
        (x, y): (i32, i32),
    ) {
        let size = (layout::length(image.width), layout::length(image.height));
        if let Some(shape) = &image.shape {
            let filling = shape.picture.as_ref().and_then(|filling| {
                let [start, across, down] = filling.corners;
                let side = |end: (i32, i32)| {
                    let part = |v: i32, whole: i32| v as f32 / 21600. * whole as f32;
                    let (x, y) = (part(end.0 - start.0, size.0), part(end.1 - start.1, size.1));
                    (x.hypot(y) * target.scale).ceil().max(1.) as u32
                };
                self.pixmap(&filling.data, [0; 4], (side(across), side(down)))
            });
            target.shape(shape, (x, y), size, filling);
            let whole = match shape.equation {
                // Its letters may reach out a little.
                Some(_) => target.clip,
                None => target.clip(x..x + size.0, y..y + size.1),
            };
            self.items(target, fonts, text, (x, y));
            target.clip = whole;
        } else {
            let place = target.place(x..x + size.0, y..y + size.1);
            self.picture(target, &image.data, image.crop, place);
        }
    }

    fn run(&mut self, target: &mut Target, fonts: &Fonts, run: &GlyphRun, x: i32, baseline: i32) {
        let ink = x + run.x..x + run.x + run.width;
        let baseline = baseline - run.rise;
        if let Some(image) = &run.image {
            let [_, _, below, left] = image.room.map(layout::length);
            let top = baseline - below - layout::length(image.height);
            self.image(target, fonts, image, &run.text, (ink.start + left, top));
            return;
        }
        // shortcut: lines have a common place and weight, read them from the font when it matters
        let thickness = run.size / 18;
        let mut rule = |y: i32| target.rect(ink.clone(), y..y + thickness, run.color);
        if run.underline {
            rule(baseline + run.size / 10);
        }
        if run.strike {
            rule(baseline - run.size * 3 / 10);
        }
        // shortcut: other objects and text without any font stay blank, draw them when a codec reads them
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

    /// The visible part of a picture, kept for the next time.
    fn pixmap(&mut self, data: &Arc<[u8]>, crop: [u32; 4], size: (u32, u32)) -> Option<&Pixmap> {
        let key = PictureKey {
            data: data.as_ptr() as usize,
            crop,
            size,
        };
        if !self.pictures.contains_key(&key) {
            let kept = self.pictures.values().filter_map(|(_, p)| p.as_ref());
            if kept.map(|p| p.data().len()).sum::<usize>() > MAX_PICTURES {
                self.pictures.clear();
            }
        }
        let drawn = self.pictures.entry(key);
        let drawn = drawn.or_insert_with(|| (data.clone(), picture(data, crop, size)));
        drawn.1.as_ref()
    }

    fn picture(
        &mut self,
        target: &mut Target,
        data: &Arc<[u8]>,
        crop: [u32; 4],
        place: (i32, i32, i32, i32),
    ) {
        let (left, top, right, bottom) = target.clipped(place);
        if left >= right || top >= bottom {
            return;
        }
        let size = ((place.2 - place.0) as u32, (place.3 - place.1) as u32);
        let Some(pixmap) = self.pixmap(data, crop, size) else {
            return;
        };
        let sides = [left, top, right, bottom].map(|v| v as f32);
        let Some(rect) = Rect::from_ltrb(sides[0], sides[1], sides[2], sides[3]) else {
            return;
        };
        let scale = (
            size.0 as f32 / pixmap.width() as f32,
            size.1 as f32 / pixmap.height() as f32,
        );
        let transform =
            Transform::from_row(scale.0, 0., 0., scale.1, place.0 as f32, place.1 as f32);
        let (spread, quality) = (SpreadMode::Pad, FilterQuality::Bilinear);
        let paint = Paint {
            shader: Pattern::new(pixmap.as_ref(), spread, quality, 1., transform),
            anti_alias: false,
            ..Paint::default()
        };
        target
            .pixmap
            .fill_rect(rect, &paint, Transform::identity(), None);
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
    /// The whole pixels of an area, at least one each way.
    fn place(&self, x: Range<i32>, y: Range<i32>) -> (i32, i32, i32, i32) {
        let pixels = |range: Range<i32>, origin: i32| {
            let start = (range.start as f32 * self.scale).round() as i32;
            let end = (range.end as f32 * self.scale).round() as i32;
            (start - origin, end.max(start + 1) - origin)
        };
        let (left, right) = pixels(x, self.origin.0);
        let (top, bottom) = pixels(y, self.origin.1);
        (left, top, right, bottom)
    }

    /// The part of a place that may be drawn on.
    fn clipped(&self, place: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
        let clip = self.clip;
        (
            place.0.max(clip.0),
            place.1.max(clip.1),
            place.2.min(clip.2),
            place.3.min(clip.3),
        )
    }

    fn pixels(&self, x: Range<i32>, y: Range<i32>) -> (i32, i32, i32, i32) {
        self.clipped(self.place(x, y))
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

    /// Draws only in this area, too, until the returned one is set again.
    fn clip(&mut self, x: Range<i32>, y: Range<i32>) -> (i32, i32, i32, i32) {
        let (left, top, right, bottom) = self.pixels(x, y);
        let whole = self.clip;
        self.clip = (
            left.max(whole.0),
            top.max(whole.1),
            right.min(whole.2),
            bottom.min(whole.3),
        );
        whole
    }

    // shortcut: a shape in the text of another is not cut off by it, mask it when a document shows one that reaches out
    fn shape(
        &mut self,
        shape: &model::Shape,
        (x, y): (i32, i32),
        (width, height): (i32, i32),
        filling: Option<&Pixmap>,
    ) {
        let at = |(px, py): (i32, i32)| {
            let place = |start: i32, size: i32, v: i32, origin: i32| {
                let v = start as f32 + size as f32 * v as f32 / 21600.;
                v * self.scale - origin as f32
            };
            (
                place(x, width, px, self.origin.0),
                place(y, height, py, self.origin.1),
            )
        };
        let mut path = PathBuilder::new();
        match &shape.outline {
            model::Outline::Ellipse => {
                let ((left, top), (right, bottom)) = (at((0, 0)), at((21600, 21600)));
                if let Some(whole) = Rect::from_ltrb(left, top, right, bottom) {
                    path.push_oval(whole);
                }
            }
            model::Outline::Corners { points, is_closed } => {
                for (i, point) in points.iter().enumerate() {
                    let (x, y) = at(*point);
                    match i {
                        0 => path.move_to(x, y),
                        _ => path.line_to(x, y),
                    }
                }
                if *is_closed {
                    path.close();
                }
            }
        }
        let Some(path) = path.finish() else {
            return;
        };
        let paint = |color: u32| {
            let [_, r, g, b] = color.to_be_bytes();
            let mut paint = Paint::default();
            paint.set_color_rgba8(r, g, b, 255);
            paint
        };
        let whole = Transform::identity();
        if let Some(shadow) = shape.shadow {
            let mut paint = paint(shadow.color);
            let [_, r, g, b] = shadow.color.to_be_bytes();
            paint.set_color_rgba8(r, g, b, 255 - shadow.clear);
            let [dx, dy] = [shadow.x, shadow.y].map(|v| v as f32 * self.scale);
            let moved = Transform::from_translate(dx, dy);
            if shape.fill.is_some() || filling.is_some() {
                let rule = FillRule::EvenOdd;
                self.pixmap.fill_path(&path, &paint, rule, moved, None);
            } else if let Some(line) = shape.line {
                let stroke = Stroke {
                    width: (line.width as f32 * self.scale).max(1.),
                    ..Stroke::default()
                };
                self.pixmap.stroke_path(&path, &paint, &stroke, moved, None);
            }
        }
        if let Some(fill) = shape.fill {
            let mut paint = paint(fill);
            if let Some(gradient) = &shape.gradient {
                let (from, to) = (at((0, 0)), at((21600, 21600)));
                let shader = shade(gradient, from, (to.0 - from.0, to.1 - from.1));
                paint.shader = shader.unwrap_or(paint.shader);
            }
            let rule = FillRule::EvenOdd;
            self.pixmap.fill_path(&path, &paint, rule, whole, None);
        }
        if let (Some(pixmap), Some(filling)) = (filling, &shape.picture) {
            let [start, across, down] = filling.corners.map(at);
            let (w, h) = (pixmap.width() as f32, pixmap.height() as f32);
            let transform = Transform::from_row(
                (across.0 - start.0) / w,
                (across.1 - start.1) / w,
                (down.0 - start.0) / h,
                (down.1 - start.1) / h,
                start.0,
                start.1,
            );
            let (spread, quality) = (SpreadMode::Pad, FilterQuality::Bilinear);
            let paint = Paint {
                shader: Pattern::new(pixmap.as_ref(), spread, quality, 1., transform),
                ..Paint::default()
            };
            let rule = FillRule::EvenOdd;
            self.pixmap.fill_path(&path, &paint, rule, whole, None);
        }
        if let Some(line) = shape.line {
            // Thinner lines would fade.
            let width = (line.width as f32 * self.scale).max(1.);
            let dashes = shape.dashes.iter().map(|v| *v as f32 * width);
            let stroke = Stroke {
                width,
                // Refuses an empty list.
                dash: StrokeDash::new(dashes.collect(), 0.),
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint(line.color), &stroke, whole, None);
            let model::Outline::Corners {
                points,
                is_closed: false,
            } = &shape.outline
            else {
                return;
            };
            let points: Vec<_> = points.iter().map(|p| at(*p)).collect();
            let (Some(first), Some(last)) = (points.first(), points.last()) else {
                return;
            };
            let size = (TIP as f32 * self.scale / 2.).max(width * 1.5);
            let stroke = Stroke {
                width,
                ..Stroke::default()
            };
            let ends = [
                (first, points.iter().find(|p| *p != first)),
                (last, points.iter().rev().find(|p| *p != last)),
            ];
            for (tip, (end, next)) in shape.tips.iter().zip(ends) {
                let (Some(tip), Some(next)) = (tip, next) else {
                    continue;
                };
                let Some(path) = outline(tip.kind, *end, *next, size) else {
                    continue;
                };
                if tip.kind != model::TipKind::Spear {
                    let inside = if tip.is_filled { line.color } else { 0xFF_FFFF };
                    let rule = FillRule::Winding;
                    self.pixmap
                        .fill_path(&path, &paint(inside), rule, whole, None);
                }
                self.pixmap
                    .stroke_path(&path, &paint(line.color), &stroke, whole, None);
            }
        }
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

/// Width of what a line ends with, as Hangul draws a medium box on a line of 0.12 mm.
// shortcut: sizes in the file and the other kinds are not measured, measure them when a sample has some
const TIP: i32 = 820;

/// What a line ends with, pointing away from `next`. `size` is half of its width.
fn outline(kind: model::TipKind, end: (f32, f32), next: (f32, f32), size: f32) -> Option<Path> {
    use model::TipKind;
    let (dx, dy) = (end.0 - next.0, end.1 - next.1);
    let length = dx.hypot(dy);
    let (dx, dy) = (dx / length * size, dy / length * size);
    let corners: &[(f32, f32)] = match kind {
        TipKind::Arrow => &[(0., 0.), (-2., 1.), (-2., -1.)],
        TipKind::Spear => &[(-2., 1.), (0., 0.), (-2., -1.)],
        TipKind::ConcaveArrow => &[(0., 0.), (-2., 1.), (-1.4, 0.), (-2., -1.)],
        TipKind::Diamond => &[(1., 0.), (0., 1.), (-1., 0.), (0., -1.)],
        TipKind::Box => &[(1., 1.), (-1., 1.), (-1., -1.), (1., -1.)],
        TipKind::Circle => return PathBuilder::from_circle(end.0, end.1, size),
    };
    let mut path = PathBuilder::new();
    for (i, (along, across)) in corners.iter().enumerate() {
        let x = end.0 + along * dx - across * dy;
        let y = end.1 + along * dy + across * dx;
        match i {
            0 => path.move_to(x, y),
            _ => path.line_to(x, y),
        }
    }
    if kind != TipKind::Spear {
        path.close();
    }
    path.finish()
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
    fn pictures_are_cropped_and_scaled_across_tiles() {
        // The left half is red, the right half is blue on top and clear below.
        let file = image::RgbaImage::from_fn(40, 40, |x, y| match (x < 20, y < 20) {
            (true, _) => image::Rgba([255, 0, 0, 255]),
            (false, true) => image::Rgba([0, 0, 255, 255]),
            (false, false) => image::Rgba([0, 0, 0, 0]),
        });
        let mut data = Cursor::new(Vec::new());
        file.write_to(&mut data, image::ImageFormat::Png).unwrap();
        let data: Arc<[u8]> = data.into_inner().into();
        assert!(is_drawn(&data) && !is_drawn(b"other"));
        let shown = |data: Arc<[u8]>| {
            let picture = model::Image {
                id: 5,
                shape: None,
                width: 2880,
                height: 2880,
                crop: [50_000, 0, 0, 0],
                room: [0; 4],
                contour: Vec::new(),
                float: None,
                data,
            };
            let paragraph = Paragraph {
                id: NodeId(1),
                style: None,
                inlines: vec![Inline::Opaque {
                    source: 5..6,
                    kind: model::OpaqueKind::Object,
                }],
                source: 0..9,
                parent: 0,
                ends_section: false,
                format: ParagraphFormat::default(),
            };
            let document = Document {
                version: 0,
                blocks: vec![Arc::new(Block::Paragraph(paragraph))],
                styles: Arc::new(Styles {
                    images: [(5, Arc::new(picture))].into(),
                    ..Styles::default()
                }),
            };
            let mut fonts = Fonts::system();
            let pages = layout::pages::pages(&document, &mut fonts, &mut Default::default());
            let mut rasterizer = CpuRasterizer::default();
            let side = 2 * TILE;
            let whole = rasterizer.area(&pages[0], &fonts, 96., (0, 0), (side, side));
            let tile = rasterizer.tile(&pages[0], &fonts, 96., 1, 0);
            for (x, y) in (0..TILE).flat_map(|y| (0..TILE).map(move |x| (x, y))) {
                assert_eq!(tile.pixel(x, y), whole.pixel(TILE + x, y), "{x} {y}");
            }
            whole
        };
        let whole = shown(data);
        let is = |color: [u8; 3]| {
            let pixels = whole.data().chunks(4).enumerate();
            let found = pixels.filter(|(_, p)| p[..3] == color).map(|(i, _)| i);
            found.collect::<Vec<_>>()
        };
        // Two inches wide, and the upper half of two inches high.
        let blue = is([0, 0, 255]).len();
        assert!((192 * 94..=192 * 98).contains(&blue), "{blue}");
        assert!(is([255, 0, 0]).is_empty());
        let broken = shown(b"broken".as_slice().into());
        assert!(broken.data().iter().all(|v| *v == 255));
    }

    #[test]
    fn shapes_are_filled_and_cut_off_their_text() {
        let shape = model::Shape {
            // The lower left half of a square.
            outline: model::Outline::Corners {
                points: vec![(0, 0), (21600, 21600), (0, 21600)],
                is_closed: true,
            },
            fill: Some(0xFF_0000),
            gradient: None,
            picture: None,
            line: None,
            dashes: Vec::new(),
            tips: [None; 2],
            shadow: None,
            text: None,
            align: model::CellAlign::Top,
            margins: Default::default(),
            parts: Vec::new(),
            equation: None,
        };
        let image = model::Image {
            id: 5,
            width: 1440,
            height: 1440,
            crop: [0; 4],
            float: None,
            room: [0; 4],
            contour: Vec::new(),
            data: Arc::default(),
            shape: Some(shape),
        };
        let text = Item::Rule {
            x: 0,
            y: 3600,
            width: 72000,
            height: 1,
            color: 0x00_00FF,
        };
        let page = Page {
            width: 21600,
            height: 21600,
            items: vec![Item::Picture {
                x: 7200,
                y: 7200,
                image: Arc::new(image),
                text: vec![text],
            }],
        };
        let fonts = Fonts::new(fontdb::Database::new());
        let pixmap = CpuRasterizer::default().area(&page, &fonts, 10., (0, 0), (30, 30));
        let color = |x, y| {
            let p = pixmap.pixel(x, y).unwrap();
            [p.red(), p.green(), p.blue()]
        };
        assert_eq!(color(11, 18), [255, 0, 0]);
        assert_eq!(color(18, 11), [255; 3]);
        let blue = (0..30).filter(|x| color(*x, 15) == [0, 0, 255]);
        assert_eq!(blue.collect::<Vec<_>>(), (10..20).collect::<Vec<_>>());
    }

    #[test]
    fn gradients_and_dashes_are_drawn() {
        let shape = model::Shape {
            outline: model::Outline::Corners {
                points: vec![(0, 0), (21600, 0), (21600, 21600), (0, 21600)],
                is_closed: true,
            },
            fill: Some(0),
            gradient: Some(model::Gradient {
                colors: vec![0xFF_FFFF, 0x00_00FF],
                angle: 0,
                center: (50, 50),
            }),
            picture: None,
            line: Some(model::Border {
                width: 720,
                color: 0xFF_0000,
            }),
            dashes: vec![8, 4],
            tips: [None; 2],
            shadow: None,
            text: None,
            align: model::CellAlign::Top,
            margins: Default::default(),
            parts: Vec::new(),
            equation: None,
        };
        let mut target = Target {
            pixmap: Pixmap::new(60, 60).unwrap(),
            origin: (0, 0),
            scale: 1. / 720.,
            clip: (0, 0, 60, 60),
        };
        target.shape(&shape, (7200, 7200), (28800, 28800), None);
        let color = |x, y| {
            let p = target.pixmap.pixel(x, y).unwrap();
            [p.red(), p.green(), p.blue()]
        };
        // White in the middle and blue at both edges.
        assert!(color(30, 30)[0] > 240);
        assert!(color(30, 12)[0] < 40 && color(30, 47)[0] < 40);
        assert_eq!(color(20, 30), color(40, 30));
        // The upper edge starts with 8 drawn and 4 left out.
        let is_red = |x| color(x, 9)[0] > 100 && color(x, 9)[2] == 0;
        assert!((11..17).all(is_red) && !(19..21).any(is_red) && (23..29).all(is_red));
    }

    #[test]
    fn pictures_fill_shapes_and_turn_with_them() {
        let shape = model::Shape {
            outline: model::Outline::Corners {
                points: vec![(0, 0), (21600, 0), (21600, 21600), (0, 21600)],
                is_closed: true,
            },
            fill: Some(0x00_FF00),
            gradient: None,
            // Turned by 90 degrees to the right.
            picture: Some(model::Filling {
                data: Arc::default(),
                corners: [(21600, 0), (21600, 21600), (0, 0)],
            }),
            line: None,
            dashes: Vec::new(),
            tips: [None; 2],
            shadow: None,
            text: None,
            align: model::CellAlign::Top,
            margins: Default::default(),
            parts: Vec::new(),
            equation: None,
        };
        // The left half is red and the right half is clear.
        let mut filling = Pixmap::new(20, 20).unwrap();
        let red = Rect::from_ltrb(0., 0., 10., 20.).unwrap();
        let mut paint = Paint::default();
        paint.set_color_rgba8(255, 0, 0, 255);
        filling.fill_rect(red, &paint, Transform::identity(), None);
        let mut target = Target {
            pixmap: Pixmap::new(40, 40).unwrap(),
            origin: (0, 0),
            scale: 0.01,
            clip: (0, 0, 40, 40),
        };
        target.shape(&shape, (1000, 1000), (2000, 2000), Some(&filling));
        let color = |x, y| {
            let p = target.pixmap.pixel(x, y).unwrap();
            [p.red(), p.green(), p.alpha()]
        };
        for x in [12, 27] {
            assert_eq!((color(x, 14), color(x, 26)), ([255, 0, 255], [0, 255, 255]));
        }
        assert_eq!(color(5, 14), [0; 3]);
    }

    #[test]
    fn shadows_lie_behind_their_shape() {
        let shape = model::Shape {
            outline: model::Outline::Ellipse,
            fill: Some(0xFF_0000),
            gradient: None,
            picture: None,
            line: None,
            dashes: Vec::new(),
            tips: [None; 2],
            shadow: Some(model::Shadow {
                x: 1000,
                y: 0,
                color: 0,
                clear: 155,
            }),
            text: None,
            align: model::CellAlign::Top,
            margins: Default::default(),
            parts: Vec::new(),
            equation: None,
        };
        let mut target = Target {
            pixmap: Pixmap::new(50, 40).unwrap(),
            origin: (0, 0),
            scale: 0.01,
            clip: (0, 0, 50, 40),
        };
        target.pixmap.fill(Color::WHITE);
        target.shape(&shape, (1000, 1000), (2000, 2000), None);
        let color = |x, y| {
            let p = target.pixmap.pixel(x, y).unwrap();
            [p.red(), p.green(), p.blue()]
        };
        assert_eq!(color(25, 20), [255, 0, 0]);
        assert_eq!(color(35, 20), [155; 3]);
        assert_eq!((color(5, 20), color(45, 20)), ([255; 3], [255; 3]));
    }

    #[test]
    fn lines_end_with_their_tips() {
        let tip = |is_filled| {
            let kind = model::TipKind::Box;
            Some(model::Tip { kind, is_filled })
        };
        let shape = model::Shape {
            outline: model::Outline::Corners {
                points: vec![(0, 0), (21600, 0)],
                is_closed: false,
            },
            fill: None,
            gradient: None,
            picture: None,
            line: Some(model::Border {
                width: 33,
                color: 0,
            }),
            dashes: Vec::new(),
            tips: [tip(true), tip(false)],
            shadow: None,
            text: None,
            align: model::CellAlign::Top,
            margins: Default::default(),
            parts: Vec::new(),
            equation: None,
        };
        let mut target = Target {
            pixmap: Pixmap::new(60, 30).unwrap(),
            origin: (0, 0),
            scale: 10. / TIP as f32,
            clip: (0, 0, 60, 30),
        };
        target.pixmap.fill(Color::WHITE);
        target.shape(&shape, (10 * TIP / 10, 15 * TIP / 10), (4 * TIP, 1), None);
        let red = |x, y| target.pixmap.pixel(x, y).unwrap().red();
        // Ten pixels wide around both ends, black inside at the first and white at the last.
        assert_eq!((red(7, 12), red(12, 17)), (0, 0));
        assert_eq!((red(47, 12), red(52, 17)), (255, 255));
        assert!(red(54, 12) < 200 && red(57, 12) == 255 && red(3, 12) == 255);
        assert_eq!(red(30, 12), 255);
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
