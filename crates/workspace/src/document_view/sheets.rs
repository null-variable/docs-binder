//! Lays out the pages of a document and draws their tiles, both meant for a background thread.

use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use gpui::{Global, RenderImage};
use image::{Frame, RgbaImage};
use layout::{
    fonts::Fonts,
    grid,
    pages::{Cache, Item, Page, pages},
};
use model::{Document, Inline, NodeId, OBJECT, OpaqueKind, grid::Workbook};
use raster::{
    CpuRasterizer, Pixmap, TILE, TileRasterizer,
    cache::{TileCache, TileKey, content},
};

/// Bytes of a drawn tile, which GPUI keeps in memory and on the graphics card.
const TILE_BYTES: usize = (TILE * TILE * 4 * 2) as usize;
// shortcut: a fixed budget, take a share of the system memory when large screens need more
const BUDGET: usize = 256 << 20;
/// Tiles that fit in the budget.
pub const MAX_TILES: usize = BUDGET / TILE_BYTES;

/// A laid out page.
pub struct Sheet {
    pub page: Page,
    /// Changes with what is on the page.
    pub content: u64,
    /// Left, top, width and height of images and other objects, which are not drawn yet.
    pub objects: Vec<(i32, i32, i32, i32)>,
}

impl Sheet {
    /// The tiles that cover `rows`, given in pixels from the top of the page.
    pub fn tiles(&self, document: u64, index: usize, dpi: f32, rows: Range<f32>) -> Vec<TileKey> {
        let (width, height) = raster::size(&self.page, dpi);
        let first = (rows.start.max(0.) as u32) / TILE;
        let last = (rows.end.max(0.).ceil() as u32).min(height).div_ceil(TILE);
        let key = |column, row| TileKey {
            document,
            page: index,
            content: self.content,
            dpi: dpi.to_bits(),
            column,
            row,
        };
        (first..last)
            .flat_map(|row| (0..width.div_ceil(TILE)).map(move |column| key(column, row)))
            .collect()
    }
}

#[derive(Default)]
struct Tools {
    /// Read when the first document is laid out.
    fonts: Option<Fonts>,
    rasterizer: CpuRasterizer,
}

/// Fonts, glyph images and drawn tiles, shared by all documents.
// shortcut: one job runs at a time, give each document its own tools when a long layout holds up other windows
#[derive(Clone)]
pub struct Engine {
    tools: Arc<Mutex<Tools>>,
    tiles: Arc<Mutex<TileCache<Arc<RenderImage>>>>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            tools: Arc::default(),
            tiles: Arc::new(Mutex::new(TileCache::new(BUDGET))),
        }
    }
}

impl Global for Engine {}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn image(tile: Pixmap) -> Option<Arc<RenderImage>> {
    let mut data = tile.take();
    // GPUI takes blue first.
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let image = RgbaImage::from_raw(TILE, TILE, data)?;
    Some(Arc::new(RenderImage::new(vec![Frame::new(image)])))
}

/// Where the objects that are not drawn are in the text of each paragraph. Page breaks are not visible,
/// and floating pictures are elsewhere.
fn objects(document: &Document) -> HashMap<NodeId, Vec<usize>> {
    let styles = &document.styles;
    let is_drawn = |start| {
        let image = styles.images.get(start);
        image.is_some_and(|image| {
            image.float.is_some() || image.shape.is_some() || raster::is_drawn(&image.data)
        })
    };
    let mut found: HashMap<NodeId, Vec<usize>> = HashMap::new();
    for p in document.paragraphs() {
        let mut at = 0;
        for inline in &p.inlines {
            if let Inline::Opaque {
                source,
                kind: OpaqueKind::Object,
            } = inline
                && !styles.page_breaks.contains(&source.start)
                && !styles.fields.contains_key(&source.start)
                && !is_drawn(&source.start)
            {
                found.entry(p.id).or_default().push(at);
            }
            at += inline.len();
        }
    }
    found
}

impl Engine {
    /// `cache` belongs to the document and may only be used with this engine.
    pub fn lay_out(&self, document: &Document, cache: &Mutex<Cache>) -> Vec<Sheet> {
        let mut tools = lock(&self.tools);
        let mut cache = lock(cache);
        let fonts = tools.fonts.get_or_insert_with(Fonts::system);
        let pages = pages(document, fonts, &mut cache);
        drop(tools);
        let objects = objects(document);
        let sheet = |page: Page| {
            let boxes = page.items.iter().flat_map(|item| {
                let (node, x, y, line) = match item {
                    Item::Line { node, x, y, line } => (node, x, y, line),
                    Item::Picture { x, y, image, .. }
                        if image.shape.is_none() && !raster::is_drawn(&image.data) =>
                    {
                        let [width, height] = [image.width, image.height].map(layout::length);
                        return vec![(*x, *y, width, height)];
                    }
                    _ => return Vec::new(),
                };
                let inside = objects.get(node).into_iter().flatten();
                let inside = inside.filter(|at| line.range.contains(at));
                let area = |at: &usize| {
                    let left = line.x(*at);
                    let width = line.x(at + OBJECT.len_utf8()) - left;
                    (x + left, *y, width, line.height)
                };
                inside.map(area).collect()
            });
            Sheet {
                content: content(&page),
                objects: boxes.collect(),
                page,
            }
        };
        pages.into_iter().map(sheet).collect()
    }

    /// Draws the tiles that still belong to `sheets`.
    pub fn draw(&self, sheets: &[Sheet], tiles: &[TileKey]) -> Vec<(TileKey, Arc<RenderImage>)> {
        let mut tools = lock(&self.tools);
        let Tools { fonts, rasterizer } = &mut *tools;
        let Some(fonts) = fonts else {
            return Vec::new();
        };
        let mut drawn = Vec::new();
        for key in tiles {
            let sheet = sheets.get(key.page).filter(|s| s.content == key.content);
            let Some(sheet) = sheet else {
                continue;
            };
            let dpi = f32::from_bits(key.dpi);
            let tile = rasterizer.tile(&sheet.page, fonts, dpi, key.column, key.row);
            drawn.extend(image(tile).map(|image| (*key, image)));
        }
        drawn
    }

    /// Draws tiles of the sheets of a workbook, whose numbers are the pages of the keys.
    pub fn draw_cells(
        &self,
        book: &Workbook,
        tiles: &[TileKey],
    ) -> Vec<(TileKey, Arc<RenderImage>)> {
        let mut tools = lock(&self.tools);
        let Tools { fonts, rasterizer } = &mut *tools;
        let fonts = fonts.get_or_insert_with(Fonts::system);
        let mut drawn = Vec::new();
        for key in tiles {
            let Some(sheet) = book.sheets.get(key.page) else {
                continue;
            };
            let dpi = f32::from_bits(key.dpi);
            // 7200 layout units are an inch.
            let side = f64::from(TILE) * 7200. / f64::from(dpi);
            let start = |tile: u32| (f64::from(tile) * side).round() as u64;
            let origin = (start(key.column), start(key.row));
            let side = side.ceil() as i32;
            let page = grid::area(book, sheet, origin, (side, side), fonts);
            let tile = rasterizer.area(&page, fonts, dpi, (0, 0), (TILE, TILE));
            drawn.extend(image(tile).map(|image| (*key, image)));
        }
        drawn
    }

    /// The tiles that still have to be drawn. The others count as used.
    pub fn missing(&self, mut tiles: Vec<TileKey>) -> Vec<TileKey> {
        let mut drawn = lock(&self.tiles);
        tiles.retain(|key| drawn.get(key).is_none());
        tiles
    }

    pub fn images(&self, tiles: &[TileKey]) -> Vec<(TileKey, Arc<RenderImage>)> {
        let mut drawn = lock(&self.tiles);
        let image = |key: &TileKey| Some((*key, drawn.get(key)?.clone()));
        tiles.iter().filter_map(image).collect()
    }

    /// Keeps drawn tiles and returns those that had to go.
    pub fn keep(&self, tiles: Vec<(TileKey, Arc<RenderImage>)>) -> Vec<Arc<RenderImage>> {
        let mut drawn = lock(&self.tiles);
        let keep = |(key, image)| drawn.insert(key, image, TILE_BYTES);
        tiles.into_iter().flat_map(keep).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{Block, CharFormat, Paragraph, ParagraphFormat, RunFormat, Styles};

    #[test]
    fn tiles_cover_the_rows_and_show_the_colors() {
        let changes = CharFormat {
            color: Some(0xc00000),
            underline: Some(true),
            ..CharFormat::default()
        };
        let paragraph = Paragraph {
            id: NodeId(1),
            style: None,
            inlines: vec![Inline::Text {
                text: "red".into(),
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
        let engine = Engine::default();
        let sheets = engine.lay_out(&document, &Mutex::default());
        assert_eq!(sheets.len(), 1);

        // US Letter has 816 by 1056 pixels.
        let places = |rows| -> Vec<_> {
            let tiles = sheets[0].tiles(1, 0, 96., rows);
            tiles.iter().map(|t| (t.column, t.row)).collect()
        };
        assert_eq!(places(300.0..400.), [(0, 1), (1, 1), (2, 1), (3, 1)]);
        assert_eq!(places(-50.0..5000.).len(), 4 * 5);
        assert!(places(-50.0..-10.).is_empty());
        assert!(places(2000.0..3000.).is_empty());

        let mut tiles = sheets[0].tiles(1, 0, 96., 0.0..200.);
        let drawn = engine.draw(&sheets, &tiles);
        assert_eq!(drawn.len(), 4);
        let bytes = drawn[0].1.as_bytes(0).unwrap();
        assert!(bytes.chunks(4).any(|p| p == [0, 0, 0xc0, 255]));
        // The page has changed since the tile was asked for.
        tiles[0].content += 1;
        assert!(engine.draw(&sheets, &tiles[..1]).is_empty());
    }
}
