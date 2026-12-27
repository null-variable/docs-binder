//! Finds the installed font for a name in the document and reads its metrics.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use fontdb::{Database, Family, ID, Query, Source, Style, Weight};
use harfrust::{Direction, FontRef, GlyphBuffer, ShapeOptions, ShaperData, UnicodeBuffer};
use skrifa::{
    MetadataProvider,
    instance::{LocationRef, Size},
};

use crate::{TWIP, names};

/// Index of a loaded font face.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FaceId(usize);

pub struct Face {
    /// The whole file, which may hold several faces.
    pub data: Arc<Vec<u8>>,
    pub index: u32,
    pub is_bold: bool,
    pub is_italic: bool,
    shaper: ShaperData,
    units_per_em: f32,
    ascent: f32,
    descent: f32,
    /// Word makes lines higher for fonts that say they cover Japanese, Chinese or Korean code pages.
    is_higher: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Request {
    name: String,
    east_asian: bool,
    bold: bool,
    italic: bool,
}

pub struct Fonts {
    db: Database,
    /// Family names as the fonts have them, by their lowercase form.
    families: HashMap<String, String>,
    // shortcut: used font files stay in memory, share them with the rasterizer's cache when memory is budgeted
    files: HashMap<PathBuf, Arc<Vec<u8>>>,
    faces: Vec<Face>,
    loaded: HashMap<ID, Option<FaceId>>,
    found: HashMap<Request, Option<FaceId>>,
}

impl Fonts {
    /// The fonts installed on this computer. Reads every font file, so keep it off the main thread.
    pub fn system() -> Self {
        let mut db = Database::new();
        db.load_system_fonts();
        Self::new(db)
    }

    pub fn new(db: Database) -> Self {
        let names = db.faces().flat_map(|f| &f.families);
        let families = names
            .map(|(name, _)| (name.to_lowercase(), name.clone()))
            .collect();
        Self {
            db,
            families,
            files: HashMap::new(),
            faces: Vec::new(),
            loaded: HashMap::new(),
            found: HashMap::new(),
        }
    }

    pub fn face(&self, id: FaceId) -> &Face {
        &self.faces[id.0]
    }

    /// The font of that name or one that looks similar. `None` when no such font is installed.
    pub fn find(
        &mut self,
        name: &str,
        east_asian: bool,
        bold: bool,
        italic: bool,
    ) -> Option<FaceId> {
        let request = Request {
            name: name.to_owned(),
            east_asian,
            bold,
            italic,
        };
        if let Some(found) = self.found.get(&request) {
            return *found;
        }
        let found =
            names::candidates(name, east_asian).find_map(|name| self.installed(name, bold, italic));
        self.found.insert(request, found);
        found
    }

    /// `face` if it has the character, or else a common font that does.
    pub fn covering(
        &mut self,
        face: Option<FaceId>,
        c: char,
        bold: bool,
        italic: bool,
    ) -> Option<FaceId> {
        if face.is_some_and(|id| self.face(id).has(c)) {
            return face;
        }
        for (name, east_asian) in names::FALLBACK {
            if let Some(id) = self.find(name, east_asian, bold, italic)
                && self.face(id).has(c)
            {
                return Some(id);
            }
        }
        face
    }

    fn installed(&mut self, name: &str, bold: bool, italic: bool) -> Option<FaceId> {
        let family = self.families.get(&name.to_lowercase())?;
        let id = self.db.query(&Query {
            families: &[Family::Name(family)],
            weight: if bold { Weight::BOLD } else { Weight::NORMAL },
            style: if italic { Style::Italic } else { Style::Normal },
            ..Query::default()
        })?;
        if let Some(loaded) = self.loaded.get(&id) {
            return *loaded;
        }
        let face = self.load(id).map(|face| {
            self.faces.push(face);
            FaceId(self.faces.len() - 1)
        });
        self.loaded.insert(id, face);
        face
    }

    fn load(&mut self, id: ID) -> Option<Face> {
        let info = self.db.face(id)?;
        let (is_bold, is_italic) = (info.weight >= Weight::SEMIBOLD, info.style != Style::Normal);
        let (source, index) = self.db.face_source(id)?;
        let path = match source {
            Source::File(path) | Source::SharedFile(path, _) => Some(path),
            Source::Binary(_) => None,
        };
        let data = match path.as_ref().and_then(|path| self.files.get(path)) {
            Some(data) => data.clone(),
            None => {
                let data = Arc::new(self.db.with_face_data(id, |data, _| data.to_vec())?);
                if let Some(path) = path {
                    self.files.insert(path, data.clone());
                }
                data
            }
        };
        let font = FontRef::from_index(&data, index).ok()?;
        let metrics = font.metrics(Size::unscaled(), LocationRef::default());
        if metrics.units_per_em == 0 {
            return None;
        }
        // Word puts the recommended gap between lines above the text.
        let ascent = metrics.ascent + metrics.leading;
        let pages = skrifa::raw::TableProvider::os2(&font)
            .ok()
            .and_then(|os2| os2.ul_code_page_range_1());
        let shaper = ShaperData::new(&font);
        Some(Face {
            index,
            is_bold,
            is_italic,
            shaper,
            units_per_em: metrics.units_per_em.into(),
            ascent,
            descent: -metrics.descent,
            is_higher: pages.is_some_and(|pages| pages & (0b1111 << 17) != 0),
            data,
        })
    }
}

impl Face {
    fn font(&self) -> FontRef<'_> {
        FontRef::from_index(&self.data, self.index).expect("parsed when the face was loaded")
    }

    fn has(&self, c: char) -> bool {
        self.font().charmap().map(c).is_some()
    }

    /// How far a glyph reaches above and below the baseline, if the font tells.
    pub(crate) fn ink(&self, glyph: u32, size: i32) -> Option<(i32, i32)> {
        let font = self.font();
        let metrics = font.glyph_metrics(Size::new(size as f32), LocationRef::default());
        let bounds = metrics.bounds(glyph.into())?;
        Some((bounds.y_max.round() as i32, -bounds.y_min.round() as i32))
    }

    /// Height above and below the baseline at a text size, both in layout units.
    pub fn extents(&self, size: i32) -> (i32, i32) {
        let (ascent, descent) = self.plain_extents(size);
        let single = (ascent + descent) / TWIP;
        let more = if self.is_higher {
            (single * 27 + 50) / 100
        } else {
            0
        };
        (ascent + more * TWIP, descent)
    }

    /// The same without the room for East Asian fonts, which a paragraph without text does not get.
    pub fn plain_extents(&self, size: i32) -> (i32, i32) {
        // The reference PDFs have lines of whole twips. Smaller parts add up to a line on a long page.
        let scaled = |v: f32| (v * size as f32 / self.units_per_em / TWIP as f32).round() as i32;
        (scaled(self.ascent) * TWIP, scaled(self.descent) * TWIP)
    }

    // shortcut: text always runs from left to right, order the runs when `bidi` is read
    pub fn shape(&self, text: &str, size: i32) -> GlyphBuffer {
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        buffer.set_direction(Direction::LeftToRight);
        let shaper = self.shaper.shaper(&self.font()).build();
        shaper.shape(buffer, ShapeOptions::new().scale(Some(size)))
    }
}
