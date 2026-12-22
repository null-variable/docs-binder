//! Reads PDF files with pdfium. Pages stay in pdfium and are not turned into the document model.
//!
//! pdfium runs one call at a time, so everything here belongs on a background thread.

mod text;

use std::{path::PathBuf, sync::OnceLock};

use pdfium_render::prelude::*;

pub use text::{Area, Character, Text};

#[derive(Clone, Debug, thiserror::Error)]
pub enum PdfError {
    #[error("PDF support is missing from this installation: {0}")]
    Library(String),
    #[error("the PDF is protected with a password")]
    Password,
    #[error("the PDF cannot be read: {0}")]
    Read(String),
}

impl From<PdfiumError> for PdfError {
    fn from(error: PdfiumError) -> Self {
        match error {
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) => {
                Self::Password
            }
            other => Self::Read(other.to_string()),
        }
    }
}

/// Whether the content is a PDF. Readers accept other bytes before the header.
pub fn is_pdf(bytes: &[u8]) -> bool {
    let start = &bytes[..bytes.len().min(1024)];
    // A ZIP file such as a DOCX may start with a PDF stored inside it.
    !start.starts_with(b"PK") && start.windows(5).any(|w| w == b"%PDF-")
}

/// Folders that belong to the app. The working directory is not one of them: a library placed
/// next to a document must not be loaded.
fn folders() -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(folder) = exe.parent()
    {
        folders.push(folder.to_owned());
        folders.push(folder.join("../Frameworks"));
        folders.push(folder.join("../lib/docs-binder"));
    }
    if cfg!(debug_assertions) {
        let fetched = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/pdfium"));
        folders.push(fetched.join(if cfg!(windows) { "bin" } else { "lib" }));
    }
    folders
}

fn pdfium() -> Result<&'static Pdfium, PdfError> {
    static PDFIUM: OnceLock<Result<Pdfium, PdfError>> = OnceLock::new();
    let load = || {
        let files = folders()
            .into_iter()
            .map(|folder| Pdfium::pdfium_platform_library_name_at_path(&folder));
        let file = files
            .into_iter()
            .find(|file| file.is_file())
            .ok_or_else(|| PdfError::Library("the pdfium library was not found".into()))?;
        Pdfium::bind_to_library(file)
            .map(Pdfium::new)
            .map_err(|e| PdfError::Library(e.to_string()))
    };
    PDFIUM.get_or_init(load).as_ref().map_err(Clone::clone)
}

pub struct Pdf {
    document: PdfDocument<'static>,
    /// Width and height of each page in points, as shown.
    sizes: Vec<(f32, f32)>,
}

impl Pdf {
    pub fn open(bytes: Vec<u8>) -> Result<Self, PdfError> {
        let document = pdfium()?.load_pdf_from_byte_vec(bytes, None)?;
        let pages = document.pages();
        let size = |i| {
            let size = pages.page_size(i)?;
            Ok((size.width().value, size.height().value))
        };
        let sizes = (0..pages.len())
            .map(size)
            .collect::<Result<_, PdfError>>()?;
        Ok(Self { document, sizes })
    }

    pub fn sizes(&self) -> &[(f32, f32)] {
        &self.sizes
    }

    /// Pixels of a page at `dpi`.
    pub fn pixels(&self, page: usize, dpi: f32) -> (u32, u32) {
        let (width, height) = self.sizes.get(page).copied().unwrap_or_default();
        let pixels = |points: f32| (points * dpi / 72.).round().max(1.) as u32;
        (pixels(width), pixels(height))
    }

    fn page(&self, page: usize) -> Result<PdfPage<'static>, PdfError> {
        let index = i32::try_from(page).map_err(|_| PdfiumError::PageIndexOutOfBounds)?;
        Ok(self.document.pages().get(index)?)
    }

    /// A square of `side` pixels with its top left corner at `left`, `top` of the page.
    /// Four bytes per pixel, blue first. Pixels beyond the page are transparent.
    pub fn tile(
        &self,
        page: usize,
        dpi: f32,
        (left, top): (u32, u32),
        side: u32,
    ) -> Result<Vec<u8>, PdfError> {
        let (width, height) = self.pixels(page, dpi);
        let page = self.page(page)?;
        let mut bitmap = PdfBitmap::empty(side as i32, side as i32, PdfBitmapFormat::BGRA)?;
        let config = PdfRenderConfig::new()
            .set_fixed_size(width as i32, height as i32)
            .set_origin(-(left as i32), -(top as i32))
            .set_format(PdfBitmapFormat::BGRA)
            .set_reverse_byte_order(false)
            .set_clear_color(PdfColor::WHITE)
            .clear_before_rendering(true);
        page.render_into_bitmap_with_config(&mut bitmap, &config)?;
        Ok(bitmap.as_raw_bytes())
    }

    /// The characters of a page in the order pdfium reads them.
    pub fn text(&self, page: usize) -> Result<Text, PdfError> {
        /// pdfium gives whole pixels, so places are asked for on a finer page.
        const FINE: f32 = 64.;
        let (width, height) = self.pixels(page, 72. * FINE);
        let page = self.page(page)?;
        // This also turns rotated and cropped pages into what is shown.
        let config = PdfRenderConfig::new().set_fixed_size(width as i32, height as i32);
        let place = |x, y| -> Result<(f32, f32), PdfError> {
            let (x, y) = page.points_to_pixels(x, y, &config)?;
            Ok((x as f32 / FINE, y as f32 / FINE))
        };
        let text = page.text()?;
        let mut characters = Vec::new();
        for c in text.chars().iter() {
            // shortcut: characters beyond U+FFFF may come as two halves and show as U+FFFD, join them when such a file turns up
            let value = c.unicode_char().unwrap_or(char::REPLACEMENT_CHARACTER);
            let area = match c.loose_bounds() {
                Ok(b) => {
                    let (x1, y1) = place(b.left(), b.top())?;
                    let (x2, y2) = place(b.right(), b.bottom())?;
                    Area {
                        left: x1.min(x2),
                        top: y1.min(y2),
                        right: x1.max(x2),
                        bottom: y1.max(y2),
                    }
                }
                // Line breaks added by pdfium have no place.
                Err(_) => Area::default(),
            };
            let origin = match c.origin() {
                Ok((x, y)) => place(x, y)?,
                Err(_) => (area.left, area.bottom),
            };
            characters.push(Character {
                value,
                area,
                origin,
            });
        }
        Ok(Text { characters })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PDF with one page per entry: its attributes and what is drawn on it.
    fn pdf(pages: &[(&str, &str)]) -> Vec<u8> {
        let kids: Vec<_> = (0..pages.len())
            .map(|i| format!("{} 0 R", 4 + i * 2))
            .collect();
        let mut objects = vec![
            "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
            format!(
                "<</Type/Pages/Count {}/Kids[{}]>>",
                pages.len(),
                kids.join(" ")
            ),
            "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_owned(),
        ];
        for (i, (attributes, content)) in pages.iter().enumerate() {
            objects.push(format!(
                "<</Type/Page/Parent 2 0 R/Resources<</Font<</F 3 0 R>>>>/Contents {} 0 R{attributes}>>",
                5 + i * 2
            ));
            let length = content.len();
            objects.push(format!("<</Length {length}>>stream\n{content}\nendstream"));
        }
        let mut file = "%PDF-1.7\n".to_owned();
        let mut places = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            places.push(file.len());
            file += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
        }
        let table = file.len();
        let count = objects.len() + 1;
        file += &format!("xref\n0 {count}\n0000000000 65535 f \n");
        for place in places {
            file += &format!("{place:010} 00000 n \n");
        }
        file += &format!("trailer<</Size {count}/Root 1 0 R>>\nstartxref\n{table}\n%%EOF");
        file.into_bytes()
    }

    #[test]
    fn content_tells_a_pdf() {
        assert!(is_pdf(b"%PDF-1.7"));
        assert!(is_pdf(b"\n\n%PDF-1.4"));
        assert!(!is_pdf(b"PK\x03\x04 %PDF-1.7"));
        assert!(!is_pdf(b""));
        assert!(matches!(
            Pdf::open(b"%PDF-".to_vec()),
            Err(PdfError::Read(_))
        ));
    }

    #[test]
    fn tiles_join_into_the_page() {
        // A red box from 10 to 30 points from the left and 20 to 40 from the top.
        let page = ("/MediaBox[0 0 100 80]", "1 0 0 rg 10 40 20 20 re f");
        let pdf = Pdf::open(pdf(&[page])).unwrap();
        assert_eq!(pdf.sizes(), [(100., 80.)]);
        assert_eq!(pdf.pixels(0, 144.), (200, 160));
        let color = |tile: &[u8], x: usize, y: usize| -> [u8; 4] {
            tile[(y * 32 + x) * 4..][..4].try_into().unwrap()
        };
        const RED: [u8; 4] = [0, 0, 255, 255];
        const WHITE: [u8; 4] = [255; 4];
        let tile = pdf.tile(0, 72., (0, 0), 32).unwrap();
        assert_eq!(tile.len(), 32 * 32 * 4);
        assert_eq!(color(&tile, 9, 25), WHITE);
        assert_eq!(color(&tile, 11, 25), RED);
        assert_eq!(color(&tile, 11, 18), WHITE);
        let below = pdf.tile(0, 72., (0, 32), 32).unwrap();
        assert_eq!(color(&below, 11, 7), RED);
        assert_eq!(color(&below, 11, 9), WHITE);
        // Beyond the edge of the page.
        let edge = pdf.tile(0, 72., (96, 64), 32).unwrap();
        assert_eq!(color(&edge, 2, 10), WHITE);
        assert_eq!(color(&edge, 20, 20), [0; 4]);
        assert!(pdf.tile(1, 72., (0, 0), 32).is_err());
    }

    #[test]
    fn text_is_found_where_it_is_shown() {
        let content = "BT /F 10 Tf 20 60 Td (Hello page) Tj 0 -20 Td (Second hello) Tj ET";
        let pages = [
            ("/MediaBox[0 0 100 80]", content),
            ("/MediaBox[0 0 100 80]/Rotate 90", content),
            ("/MediaBox[0 0 100 80]/CropBox[10 10 90 70]", content),
        ];
        let pdf = Pdf::open(pdf(&pages)).unwrap();
        assert_eq!(pdf.sizes(), [(100., 80.), (80., 100.), (80., 60.)]);

        let text = pdf.text(0).unwrap();
        let found = text.find("HELLO");
        assert_eq!(found.len(), 2);
        assert_eq!(text.copy(&found[1]), "hello");
        // The baseline is 20 points from the top.
        let areas = text.areas(&found[0]);
        assert_eq!(areas.len(), 1);
        let area = areas[0];
        assert!((area.left - 20.).abs() < 1.5, "{area:?}");
        assert!(
            area.top < 14. && area.bottom >= 19.9 && area.bottom < 25.,
            "{area:?}"
        );
        // Dragging from the first line into the second selects one area on each.
        let start = text.at(area.left - 5., 17.).unwrap();
        let end = text.at(99., 37.).unwrap();
        assert_eq!((start, end), (0, text.characters.len()));
        assert_eq!(text.areas(&(start..end)).len(), 2);
        assert_eq!(text.copy(&(start..end)), "Hello page\nSecond hello");

        // Turned clockwise, the text runs down and starts 60 points from the left.
        let turned = pdf.text(1).unwrap();
        assert_eq!(turned.areas(&(0..turned.characters.len())).len(), 2);
        let area = turned.areas(&turned.find("hello page")[0])[0];
        assert!((area.top - 20.).abs() < 1.5, "{area:?}");
        assert!(area.left > 55. && area.right < 72., "{area:?}");
        // Cropped, everything moves by the part that is cut off.
        let cropped = pdf.text(2).unwrap();
        let area = cropped.areas(&cropped.find("hello")[0])[0];
        assert!((area.left - 10.).abs() < 1.5, "{area:?}");
        assert!(area.bottom >= 9.9 && area.bottom < 15., "{area:?}");
    }
}
