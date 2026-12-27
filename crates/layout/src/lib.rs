//! Places document content without any platform text API, so that it breaks at the same spots on
//! every computer. Lengths are whole numbers of 1/7200 inch.

mod equation;
pub mod fonts;
pub mod grid;
pub mod names;
pub mod pages;

use std::{
    collections::{HashMap, hash_map::Entry},
    ops::Range,
    sync::Arc,
};

use crate::pages::Item;
use fonts::{FaceId, Fonts};
use icu_segmenter::LineSegmenter;
use model::{
    Align, CharFormat, Gap, Image, Inline, Label, LineSpacing, OpaqueKind, Paragraph,
    ParagraphFormat, Profile, RunFormat, Script, Styles, TabAlign, TabStop,
};

/// A twip in layout units.
pub const TWIP: i32 = 5;
/// Half a point in layout units.
const HALF_POINT: i32 = 50;
/// Size of superscripts and subscripts in percent of the text around them, as LibreOffice has it.
const SCRIPT_SIZE: i32 = 58;
/// Distance between tab stops when the document gives none.
const TAB: i32 = 720 * TWIP;

/// The least room next to a picture that gets text, an inch as in Word.
const LEAST_ROOM: i32 = 7200;

/// Room that text keeps free, from the corner of the paragraph's area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
    /// Text goes only where the most room is left, not on both sides.
    pub widest: bool,
}

/// How far a line at `y` has to move down to find room, and where each part of that room starts and ends.
fn room(areas: &[Area], y: i32, height: i32, width: i32) -> (i32, Vec<(i32, i32)>) {
    let mut top = y;
    loop {
        let end = top.saturating_add(height);
        let mut near: Vec<_> = areas
            .iter()
            .filter(|a| a.top < end && a.bottom > top && a.left < width && a.right > 0)
            .collect();
        let Some(next) = near.iter().map(|a| a.bottom).min() else {
            return (top - y, vec![(0, width)]);
        };
        near.sort_by_key(|a| a.left);
        let (mut x, mut parts) = (0, Vec::new());
        for (left, right) in near
            .iter()
            .map(|a| (a.left, a.right))
            .chain([(width, width)])
        {
            if left - x >= LEAST_ROOM {
                parts.push((x, left));
            }
            x = x.max(right);
        }
        if near.iter().any(|a| a.widest) {
            // The first one of the same size.
            let widest = parts.iter().rev().max_by_key(|(from, to)| to - from);
            parts = widest.copied().into_iter().collect();
        }
        if !parts.is_empty() {
            return (top - y, parts);
        }
        top = next;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Line {
    /// Byte offsets in the text of the paragraph.
    pub range: Range<usize>,
    pub height: i32,
    /// Distance from the top of the line.
    pub baseline: i32,
    /// Part of the height, below the text, that may hang over the end of a page.
    pub spare: i32,
    /// Part of `spare` that the last line of a table cell does not get.
    cut: i32,
    /// Room above the line that a picture takes.
    skip: i32,
    /// What follows goes on a new page.
    pub ends_page: bool,
    /// Text of the number or bullet in front, whose glyphs come first in `runs`.
    pub label: String,
    pub runs: Vec<GlyphRun>,
    /// Byte offset and left edge of each character, from the left edge of the paragraph's area.
    stops: Vec<(usize, i32)>,
    /// Where the last character ends.
    end: i32,
}

impl Line {
    /// Where the caret before the character at `index` goes.
    pub fn x(&self, index: usize) -> i32 {
        let i = self.stops.partition_point(|(at, _)| *at < index);
        self.stops.get(i).map_or(self.end, |(_, x)| *x)
    }

    /// The offset whose caret is closest to `x`. In front of a line break rather than after it.
    pub fn index_at(&self, x: i32) -> usize {
        let stops = self.stops.iter().copied();
        stops
            .chain([(self.range.end, self.end)])
            .min_by_key(|(_, stop)| stop.abs_diff(x))
            .map_or(self.range.start, |(at, _)| at)
    }
}

/// Glyphs of one font, size and look within a line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GlyphRun {
    /// `None` when no font on this computer can show the text.
    pub face: Option<FaceId>,
    pub size: i32,
    /// The text is bold but the face is not, so the glyphs have to be thickened.
    pub embolden: bool,
    /// The text is italic but the face is not, so the glyphs have to be slanted.
    pub slant: bool,
    /// Width of the glyphs in percent of what the face has.
    pub stretch: u32,
    /// How far the text stands above the baseline of the line, negative when it is below.
    pub rise: i32,
    /// 0xRRGGBB
    pub color: u32,
    pub underline: bool,
    pub strike: bool,
    /// From the left edge of the paragraph's area.
    pub x: i32,
    pub width: i32,
    pub glyphs: Vec<Glyph>,
    /// Its bottom is at the baseline, moved by `rise`.
    pub image: Option<Arc<Image>>,
    /// Text of a shape, from its top left corner.
    pub text: Vec<Item>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Glyph {
    pub id: u32,
    /// From the left edge of the paragraph's area.
    pub x: i32,
    /// Upwards from the baseline.
    pub y: i32,
    /// Byte offset of its character in the text of the paragraph, 0 in a label.
    pub at: usize,
}

/// Text of one font and look.
struct Run {
    face: Option<FaceId>,
    size: i32,
    embolden: bool,
    slant: bool,
    stretch: u32,
    rise: i32,
    color: u32,
    underline: bool,
    strike: bool,
    ascent: i32,
    descent: i32,
    /// Part of the ascent that is only there for East Asian fonts.
    more: i32,
    image: Option<Arc<Image>>,
    text: Vec<Item>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Space,
    Tab,
    Break,
    PageBreak,
}

/// The smallest part that is never cut, usually a character.
struct Atom {
    at: usize,
    kind: Kind,
    run: usize,
    advance: i32,
    /// Id and offset from where the atom starts.
    glyphs: Vec<(u32, i32, i32)>,
}

/// What a paragraph shows that depends on the text around it.
#[derive(Default, Clone, Copy)]
pub struct Numbers<'a> {
    /// In front of the first line.
    pub label: Option<&'a Label>,
    /// Shown in place of objects, by the start of their source.
    pub fields: Option<&'a HashMap<usize, String>>,
}

/// Breaks the paragraph into lines that fit `width`.
/// `on_fill` tells that it is in a filled cell. Lines keep off the `areas`.
pub fn paragraph(
    p: &Paragraph,
    styles: &Styles,
    width: i32,
    on_fill: bool,
    numbers: Numbers,
    areas: &[Area],
    fonts: &mut Fonts,
) -> Vec<Line> {
    let Numbers { label, fields } = numbers;
    let format = styles.layout(p);
    let shown = |format: CharFormat| CharFormat {
        color: format.color.filter(|c| on_fill || readable(*c)),
        ..format
    };
    let resolve = |format: &RunFormat| shown(styles.resolve(p, format));
    let text = p.text();
    let mut shaped = Shaped {
        profile: styles.profile,
        default_tab: styles.default_tab,
        ..Shaped::default()
    };
    if let Some(label) = label {
        shaped.text(&label.text, 0, &shown(label.format.clone()), fonts);
        let width = shaped.atoms.iter().map(|a| a.advance).sum::<i32>();
        let before = match label.align {
            Align::Center => width / 2,
            Align::Right => width,
            Align::Left | Align::Justify => 0,
        };
        if label.gap == Gap::Space {
            shaped.text(" ", 0, &shown(label.format.clone()), fonts);
        }
        shaped.label = Some(ShapedLabel {
            text: label.text.clone(),
            atoms: std::mem::take(&mut shaped.atoms),
            before,
            gap: label.gap,
            size: label.format.half_points.unwrap_or(20) as i32 * HALF_POINT,
            hangs: label.hangs,
        });
    }
    let mut at = 0;
    let mut last = None;
    for inline in &p.inlines {
        match inline {
            Inline::Text { text, format } => {
                let format = resolve(format);
                shaped.text(text, at, &format, fonts);
                last = Some(format);
            }
            Inline::Opaque {
                kind: OpaqueKind::Object,
                source,
            } => {
                let format = last.clone();
                let format = format.unwrap_or_else(|| resolve(&RunFormat::default()));
                if let Some(number) = fields.and_then(|f| f.get(&source.start)) {
                    let first = shaped.atoms.len();
                    shaped.text(number, at, &format, fonts);
                    // All of it stands for the one character of the object.
                    shaped.atoms[first..].iter_mut().for_each(|a| a.at = at);
                    at += inline.len();
                    continue;
                }
                let image = styles.images.get(&source.start);
                if image.is_some_and(|image| image.float.is_some()) {
                    // It is drawn elsewhere and only the caret stops here, in a line as high as without it.
                    let face = find(fonts, &format, false);
                    let run = shaped.run(&format, face.map(|id| (id, &mut *fonts)));
                    if let (Profile::Word, Some(id)) = (styles.profile, face) {
                        let run = &mut shaped.runs[run];
                        (run.ascent, run.descent) = fonts.face(id).plain_extents(run.size);
                        run.more = 0;
                    }
                    shaped.atom(at, Kind::Text, run, 0);
                    at += inline.len();
                    continue;
                }
                let run = shaped.run(&format, None);
                // shortcut: objects other than images take the room of one character, read their size when they are drawn
                let mut advance = shaped.runs[run].size;
                if let Some(image) = image {
                    let run = &mut shaped.runs[run];
                    let [above, right, below, left] = image.room.map(length);
                    advance = left + length(image.width) + right;
                    let height = above + length(image.height) + below;
                    // Hangul puts the baseline of images where that of text as high would be.
                    let equation = image.shape.as_ref().and_then(|s| s.equation.as_ref());
                    run.ascent = match (equation, styles.profile) {
                        (Some(e), _) => {
                            let own = i64::from(length(image.height));
                            above + (own * i64::from(e.baseline.min(100)) / 100) as i32
                        }
                        (None, Profile::Hwp) => (i64::from(height) * 85 / 100) as i32,
                        (None, Profile::Word) => height,
                    };
                    (run.descent, run.more) = (height - run.ascent, 0);
                    (run.rise, run.underline, run.strike) = (-run.descent, false, false);
                    run.image = Some(image.clone());
                    run.text = pages::shape_text(image, fonts);
                }
                let kind = match styles.page_breaks.contains(&source.start) {
                    true => Kind::PageBreak,
                    false => Kind::Text,
                };
                shaped.atom(at, kind, run, advance);
            }
            Inline::Opaque { .. } => {}
        }
        at += inline.len();
    }
    // Decides how high a line without text is.
    let empty = CharFormat {
        script: None,
        ..last.unwrap_or_else(|| resolve(&RunFormat::default()))
    };
    let face = find(fonts, &empty, false);
    let empty = shaped.run(&empty, face.map(|id| (id, &mut *fonts)));
    if let (Profile::Word, true, Some(id)) = (styles.profile, text.is_empty(), face) {
        let run = &mut shaped.runs[empty];
        (run.ascent, run.descent) = fonts.face(id).plain_extents(run.size);
        run.more = 0;
    }
    shaped.shape_leaders(&format.tabs, fonts);
    shaped.lines(&text, &format, width, empty, areas)
}

/// The size of an image in layout units, at most the 22 inches of other lengths.
pub fn length(twips: u32) -> i32 {
    twips.min(31680) as i32 * TWIP
}

/// Whether text in this color shows on white paper.
// shortcut: light text outside of filled cells is drawn black, drop this when shading behind text is drawn
fn readable(color: u32) -> bool {
    let [_, r, g, b] = color.to_be_bytes().map(u32::from);
    r * 299 + g * 587 + b * 114 < 200_000
}

fn find(fonts: &mut Fonts, format: &CharFormat, east_asian: bool) -> Option<FaceId> {
    let default = if east_asian {
        "바탕"
    } else {
        "Times New Roman"
    };
    let name = names::font_of(format, east_asian).unwrap_or(default);
    let (bold, italic) = (format.bold == Some(true), format.italic == Some(true));
    fonts.find(name, east_asian, bold, italic)
}

#[derive(Default)]
struct Shaped {
    profile: Profile,
    runs: Vec<Run>,
    atoms: Vec<Atom>,
    label: Option<ShapedLabel>,
    default_tab: Option<u32>,
    /// Glyph and width of the characters that fill tabs, by the run of the tab.
    leaders: HashMap<(usize, char), (u32, i32)>,
}

struct ShapedLabel {
    text: String,
    atoms: Vec<Atom>,
    /// How far it reaches out to the left of where the first line starts.
    before: i32,
    gap: Gap,
    size: i32,
    hangs: bool,
}

impl Shaped {
    fn run(&mut self, format: &CharFormat, face: Option<(FaceId, &mut Fonts)>) -> usize {
        // 10 pt is what the format means when none is given.
        let size = format.half_points.unwrap_or(20) as i32 * HALF_POINT;
        let (ascent, descent) = match (self.profile, &face) {
            // Hangul makes lines as high as the text size, whatever the font.
            (Profile::Hwp, _) => (size * 85 / 100, size - size * 85 / 100),
            (Profile::Word, Some((id, fonts))) => fonts.face(*id).extents(size),
            (Profile::Word, None) => (size, size * 3 / 10),
        };
        let more = match (self.profile, &face) {
            (Profile::Word, Some((id, fonts))) => ascent - fonts.face(*id).plain_extents(size).0,
            _ => 0,
        };
        // The small text keeps the top or the bottom of the full size, so lines stay as high as they are.
        // LibreOffice leaves the East Asian room out of the top.
        let small = |v: i32| v * SCRIPT_SIZE / 100;
        let top = ascent - more;
        let (size, rise) = match format.script {
            Some(Script::Super) => (small(size), top - small(top)),
            Some(Script::Sub) => (small(size), small(descent) - descent),
            Some(Script::Normal) | None => (size, 0),
        };
        let (is_bold, is_italic) = face.as_ref().map_or((false, false), |(id, fonts)| {
            let face = fonts.face(*id);
            (face.is_bold, face.is_italic)
        });
        self.runs.push(Run {
            face: face.map(|(id, _)| id),
            size,
            embolden: format.bold == Some(true) && !is_bold,
            slant: format.italic == Some(true) && !is_italic,
            // The range Word allows.
            stretch: format.stretch.unwrap_or(100).clamp(1, 600),
            rise,
            color: format.color.unwrap_or(0),
            underline: format.underline == Some(true),
            strike: format.strike == Some(true),
            ascent,
            descent,
            more,
            image: None,
            text: Vec::new(),
        });
        self.runs.len() - 1
    }

    fn atom(&mut self, at: usize, kind: Kind, run: usize, advance: i32) {
        self.atoms.push(Atom {
            at,
            kind,
            run,
            advance,
            glyphs: Vec::new(),
        });
    }

    fn text(&mut self, text: &str, at: usize, format: &CharFormat, fonts: &mut Fonts) {
        let (bold, italic) = (format.bold == Some(true), format.italic == Some(true));
        for (part, east_asian) in names::scripts(text) {
            let wanted = find(fonts, format, east_asian);
            let mut start = part.start;
            let mut current: Option<Option<FaceId>> = None;
            for (i, c) in text[part.clone()].char_indices() {
                let i = part.start + i;
                // Spaces, breaks and marks stay with the text before them.
                let keeps = c.is_whitespace() || names::is_mark(c);
                let face = match current {
                    Some(face) if keeps => face,
                    _ if keeps => wanted,
                    _ => fonts.covering(wanted, c, bold, italic),
                };
                if current.is_some_and(|current| current != face) {
                    let face = current.flatten();
                    self.shape(&text[start..i], at + start, format, face, east_asian, fonts);
                    start = i;
                }
                current = Some(face);
            }
            let rest = &text[start..part.end];
            let face = current.flatten();
            self.shape(rest, at + start, format, face, east_asian, fonts);
        }
    }

    /// Adds text that one face shows, as wide and as far apart as the format says.
    fn shape(
        &mut self,
        text: &str,
        at: usize,
        format: &CharFormat,
        face: Option<FaceId>,
        east_asian: bool,
        fonts: &mut Fonts,
    ) {
        let first = self.atoms.len();
        self.shape_plain(text, at, format, face, east_asian, fonts);
        for atom in &mut self.atoms[first..] {
            if matches!(atom.kind, Kind::Tab | Kind::Break) {
                continue;
            }
            let run = &self.runs[atom.run];
            if format.half_spaces == Some(true) && text[atom.at - at..].starts_with(' ') {
                atom.advance = run.size / 2;
            }
            let stretched = |v: i32| (i64::from(v) * i64::from(run.stretch) / 100) as i32;
            // The range Word allows.
            let spacing = format.letter_spacing.unwrap_or(0).clamp(-31680, 31680) * TWIP;
            atom.advance = (stretched(atom.advance) + spacing).max(0);
            for (_, x, _) in &mut atom.glyphs {
                *x = stretched(*x);
            }
        }
    }

    fn shape_plain(
        &mut self,
        text: &str,
        at: usize,
        format: &CharFormat,
        face: Option<FaceId>,
        east_asian: bool,
        fonts: &mut Fonts,
    ) {
        if text.is_empty() {
            return;
        }
        let run = self.run(format, face.map(|id| (id, &mut *fonts)));
        let size = self.runs[run].size;
        let kind = |i: usize| match text[i..].chars().next() {
            Some(' ' | '\u{3000}') => Kind::Space,
            Some('\t') => Kind::Tab,
            Some('\n') => Kind::Break,
            _ => Kind::Text,
        };
        let Some(face) = face else {
            for (i, _) in text.char_indices() {
                let advance = if east_asian { size } else { size / 2 };
                self.atom(at + i, kind(i), run, advance);
            }
            return;
        };
        let buffer = fonts.face(face).shape(text, size);
        let mut last = None;
        for (info, position) in buffer.glyph_infos().iter().zip(buffer.glyph_positions()) {
            let i = info.cluster as usize;
            if last != Some(i) {
                self.atom(at + i, kind(i), run, 0);
                last = Some(i);
            }
            let Some(atom) = self.atoms.last_mut() else {
                continue;
            };
            if matches!(atom.kind, Kind::Tab | Kind::Break) {
                continue;
            }
            let x = atom.advance + position.x_offset;
            atom.glyphs.push((info.glyph_id, x, position.y_offset));
            atom.advance += position.x_advance;
        }
    }

    fn shape_leaders(&mut self, tabs: &[TabStop], fonts: &mut Fonts) {
        for leader in tabs.iter().filter_map(|tab| tab.leader) {
            for atom in self.atoms.iter().filter(|a| a.kind == Kind::Tab) {
                let run = &self.runs[atom.run];
                let (Some(face), Entry::Vacant(place)) =
                    (run.face, self.leaders.entry((atom.run, leader)))
                else {
                    continue;
                };
                let buffer = fonts
                    .face(face)
                    .shape(leader.encode_utf8(&mut [0; 4]), run.size);
                let glyph = buffer.glyph_infos().first().map(|g| g.glyph_id);
                let width = buffer.glyph_positions().first().map(|p| p.x_advance);
                if let (Some(glyph), Some(width @ 1..)) = (glyph, width) {
                    place.insert((glyph, width));
                }
            }
        }
    }

    /// The tab stop after `x`. The left indent is one too, for a first line that hangs out.
    fn stop(&self, tabs: &[TabStop], x: i32, indent: i32, edge: i32) -> TabStop {
        let left = |at| TabStop {
            at,
            align: TabAlign::Left,
            leader: None,
        };
        // Text at the end of a line may have its stop a little outside of the margin.
        let set = tabs
            .iter()
            .filter_map(|tab| match (tab.align, tab.at * TWIP) {
                (TabAlign::Clear, _) => None,
                (TabAlign::Left, at) => (at <= edge).then_some(TabStop { at, ..*tab }),
                (_, at) => Some(TabStop {
                    at: at.min(edge),
                    ..*tab
                }),
            });
        let next = set.into_iter().find(|tab| tab.at > x).unwrap_or_else(|| {
            let distance = self.default_tab.filter(|v| *v > 0).map_or(TAB, length);
            left((x.div_euclid(distance) + 1) * distance)
        });
        match x < indent && indent < next.at {
            true => left(indent),
            false => next,
        }
    }

    /// How much of the text after a tab stands in front of the stop.
    fn before_stop(&self, text: &str, from: usize, align: TabAlign) -> i32 {
        let ends = |a: &Atom| {
            matches!(a.kind, Kind::Tab | Kind::Break | Kind::PageBreak)
                || align == TabAlign::Decimal && text[a.at..].starts_with('.')
        };
        let atoms = self.atoms[from..].iter().take_while(|a| !ends(a));
        let width = || atoms.fold(0i32, |sum, a| sum.saturating_add(a.advance));
        match align {
            TabAlign::Left | TabAlign::Clear => 0,
            TabAlign::Center => width() / 2,
            TabAlign::Right | TabAlign::Decimal => width(),
        }
    }

    /// The characters that fill a tab. Those of all lines stand below each other.
    fn leader(&self, tab: &Atom, leader: char, (x, advance): (i32, i32)) -> Vec<GlyphRun> {
        let Some((glyph, width)) = self.leaders.get(&(tab.run, leader)) else {
            return Vec::new();
        };
        let first = (x + width - 1).div_euclid(*width);
        let end = (x + advance).div_euclid(*width);
        let placed: Vec<_> = (first..end).map(|i| (i * width, *width)).collect();
        let atoms = placed.iter().map(|_| Atom {
            at: tab.at,
            kind: Kind::Text,
            run: tab.run,
            advance: *width,
            glyphs: vec![(*glyph, 0, 0)],
        });
        self.glyph_runs(&atoms.collect::<Vec<_>>(), &placed)
    }

    fn lines(
        &self,
        text: &str,
        format: &ParagraphFormat,
        width: i32,
        empty: usize,
        areas: &[Area],
    ) -> Vec<Line> {
        let twips = |v: Option<u32>| v.unwrap_or(0) as i32 * TWIP;
        let mut indent = twips(format.indent_left);
        let first = (format.first_line.unwrap_or(0) * TWIP).max(-indent);
        let right = width - twips(format.indent_right);
        let breaks = breaks(text, format.break_words == Some(true));
        let at = |i: usize| self.atoms.get(i).map_or(text.len(), |a| a.at);

        let mut lines: Vec<Line> = Vec::new();
        let mut start = 0;
        let mut y = 0i32;
        loop {
            let label = self.label.as_ref().filter(|_| lines.is_empty());
            let (skip, parts) = if areas.is_empty() {
                (0, vec![(0, width)])
            } else {
                // The height is not known before the line is filled, its first character has to do.
                // Places of floating pictures in front of it are not as high.
                let is_place =
                    |a: &&Atom| a.kind == Kind::Text && a.advance == 0 && a.glyphs.is_empty();
                let places = self.atoms[start..].iter().take_while(is_place).count();
                let next = &self.atoms[start..self.atoms.len().min(start + places + 1)];
                let (_, height, spare, _) = self.height(&[], next, empty, format.line_spacing);
                // Room that line spacing adds below the text may be next to a picture, as in LibreOffice.
                room(areas, y, height - spare, width)
            };
            let mut edge = right.min(parts[0].1);
            let mut left = (indent + if lines.is_empty() { first } else { 0 }).max(parts[0].0);
            let mut labelled: Vec<(i32, i32)> = Vec::new();
            if let Some(label) = label {
                left -= label.before;
                for atom in &label.atoms {
                    labelled.push((left, atom.advance));
                    left += atom.advance;
                }
                left = match label.gap {
                    Gap::Tab if left < indent => {
                        let mut set = format.tabs.iter().filter(|t| t.align != TabAlign::Clear);
                        let set = set.find(|t| t.at * TWIP > left);
                        set.map_or(indent, |t| indent.min(t.at * TWIP))
                    }
                    Gap::Tab => self.stop(&format.tabs, left, indent, edge).at,
                    Gap::Space | Gap::Nothing => left,
                    // At most a few times the size, and the 22 inches of other lengths.
                    Gap::Percent(v) => left + label.size / 100 * v.min(1000) as i32,
                    Gap::Length(v) => left + v.min(31680) as i32 * TWIP,
                };
                if label.hangs {
                    indent = indent.max(left);
                }
            }
            // Position and width of each atom.
            let mut placed: Vec<(i32, i32)> = Vec::new();
            let mut runs = Vec::new();
            let mut end = start;
            let mut is_broken = false;
            for (i, (from, to)) in parts.iter().enumerate() {
                if i > 0 {
                    (left, edge) = (indent.max(*from), right.min(*to));
                }
                let begin = end;
                // Something has to go on the line, but a word is not cut while there is more room.
                let has_to_fit = begin == start && i + 1 == parts.len();
                let mut x = left;
                let mut leaders = Vec::new();
                let mut opportunity = None;
                while let Some(atom) = self.atoms.get(end) {
                    if end > begin
                        && self.atoms[end - 1].at < atom.at
                        && breaks.binary_search(&atom.at).is_ok()
                    {
                        opportunity = Some(end);
                    }
                    let advance = match atom.kind {
                        Kind::Tab => {
                            let stop = self.stop(&format.tabs, x, indent, edge);
                            leaders.extend(stop.leader.map(|c| (end, c)));
                            let before = self.before_stop(text, end + 1, stop.align);
                            (stop.at - x).saturating_sub(before).max(0)
                        }
                        Kind::Break | Kind::PageBreak => 0,
                        _ => atom.advance,
                    };
                    // Spaces at the end of a line may reach past the edge.
                    let fits =
                        atom.kind == Kind::Space || x + advance <= edge || may_hang(text, atom.at);
                    if !fits && (end > begin || !has_to_fit) {
                        // A word longer than the line is cut where it stops fitting.
                        end = opportunity.unwrap_or(if has_to_fit { end } else { begin });
                        break;
                    }
                    placed.push((x, advance));
                    x += advance;
                    end += 1;
                    if matches!(atom.kind, Kind::Break | Kind::PageBreak) {
                        is_broken = true;
                        break;
                    }
                }
                placed.truncate(end - start);
                let atoms = &self.atoms[begin..end];
                let is_last = is_broken || end == self.atoms.len();
                let part = &mut placed[begin - start..];
                let shift = align(atoms, part, left, edge, format.align, is_last);
                if i == 0 {
                    labelled.iter_mut().for_each(|(x, _)| *x += shift);
                    runs = self.glyph_runs(label.map_or(&[][..], |l| &l.atoms), &labelled);
                }
                runs.extend(self.glyph_runs(atoms, part));
                for (i, leader) in leaders.into_iter().filter(|(i, _)| *i < end) {
                    runs.extend(self.leader(&self.atoms[i], leader, part[i - begin]));
                }
                if is_last {
                    break;
                }
            }
            let atoms = &self.atoms[start..end];
            let text_of_label = label.map_or(String::new(), |l| l.text.clone());
            let label = label.map_or(&[][..], |l| &l.atoms);

            let ends_page = atoms.last().is_some_and(|a| a.kind == Kind::PageBreak);
            let (baseline, height, spare, cut) =
                self.height(label, atoms, empty, format.line_spacing);
            let room = (edge - left).max(0);
            let end_x = match (placed.last(), format.align.unwrap_or_default()) {
                (Some((x, advance)), _) => x + advance,
                (None, Align::Center) => left + room / 2,
                (None, Align::Right) => left + room,
                (None, Align::Left | Align::Justify) => left,
            };
            let stops = atoms.iter().zip(&placed).map(|(a, (x, _))| (a.at, *x));
            let mut stops: Vec<_> = stops.collect();
            stops.dedup_by_key(|(at, _)| *at);
            lines.push(Line {
                range: at(start)..at(end),
                height,
                baseline,
                spare,
                cut,
                skip,
                ends_page,
                label: text_of_label,
                runs,
                stops,
                end: end_x,
            });
            y = y.saturating_add(skip).saturating_add(height);
            start = end;
            // A line break at the very end is followed by an empty line, a page break is not.
            if start == self.atoms.len() && (!is_broken || ends_page) {
                return lines;
            }
        }
    }

    /// Distance from the top to the baseline and to the bottom, the room added below the text,
    /// and the part of it that the last line of a table cell does not get.
    fn height(
        &self,
        label: &[Atom],
        atoms: &[Atom],
        empty: usize,
        spacing: Option<LineSpacing>,
    ) -> (i32, i32, i32, i32) {
        // Without text, the size of the paragraph counts next to that of its label.
        let only = atoms.is_empty().then_some(&self.runs[empty]);
        let used = label.iter().chain(atoms).map(|a| &self.runs[a.run]);
        let used = used.chain(only);
        let highest = |a: (i32, i32), run: &Run| (a.0.max(run.ascent), a.1.max(run.descent));
        let (ascent, descent) = used.clone().fold((0, 0), highest);
        let single = ascent + descent;
        // Hangul and LibreOffice multiply the height of the text, not that of images.
        let text = used.clone().filter(|run| run.image.is_none());
        let multiplied = match text.fold((0, 0), highest) {
            (0, 0) => used.clone().map(|run| run.size).max().unwrap_or(0),
            (ascent, descent) => ascent + descent,
        };
        let multiplied = multiplied.min(single);
        let height = match spacing {
            None => single,
            Some(LineSpacing::Multiple(v)) => {
                let height = (i64::from(multiplied / TWIP) * i64::from(v) / 240) as i32 * TWIP;
                single - multiplied + height
            }
            Some(LineSpacing::AtLeast(v)) => single.max(v as i32 * TWIP),
            Some(LineSpacing::Exactly(v)) => {
                // LibreOffice puts the baseline at four fifths of an exact height, whatever the font.
                let height = v as i32 * TWIP;
                return (height / 5 * 4, height, 0, 0);
            }
        };
        // Word adds the room of a multiple below the text, and any other room above it.
        match spacing {
            Some(LineSpacing::Multiple(v)) if height > single => {
                // At the end of a cell LibreOffice multiplies the height without East Asian room.
                let plain = used.map(|run| run.ascent - run.more).max();
                let plain = plain.unwrap_or(ascent) + descent;
                let last = i64::from(plain / TWIP) * (i64::from(v) - 240) / 240;
                let spare = height - single;
                (ascent, height, spare, (spare - last as i32 * TWIP).max(0))
            }
            _ => (height - descent, height, 0, 0),
        }
    }

    fn glyph_runs(&self, atoms: &[Atom], placed: &[(i32, i32)]) -> Vec<GlyphRun> {
        let mut runs: Vec<GlyphRun> = Vec::new();
        let mut current = None;
        for (atom, (x, advance)) in atoms.iter().zip(placed) {
            let run = &self.runs[atom.run];
            if current != Some(atom.run) {
                current = Some(atom.run);
                runs.push(GlyphRun {
                    face: run.face,
                    size: run.size,
                    embolden: run.embolden,
                    slant: run.slant,
                    stretch: run.stretch,
                    rise: run.rise,
                    color: run.color,
                    underline: run.underline,
                    strike: run.strike,
                    x: *x,
                    width: 0,
                    glyphs: Vec::new(),
                    image: run.image.clone(),
                    text: run.text.clone(),
                });
            }
            let Some(line) = runs.last_mut() else {
                continue;
            };
            line.width = x + advance - line.x;
            line.glyphs
                .extend(atom.glyphs.iter().map(|(id, dx, dy)| Glyph {
                    id: *id,
                    x: x + dx,
                    y: *dy,
                    at: atom.at,
                }));
        }
        runs
    }
}

/// Moves the atoms of a line to where the alignment wants them. Returns how far the first one moved.
// shortcut: only spaces are widened, also widen the gaps between Chinese and Japanese characters when such text is laid out
fn align(
    atoms: &[Atom],
    placed: &mut [(i32, i32)],
    left: i32,
    edge: i32,
    align: Option<Align>,
    is_last: bool,
) -> i32 {
    let is_ink = |a: &Atom| !matches!(a.kind, Kind::Space | Kind::Break | Kind::PageBreak);
    let ink = atoms.iter().rposition(is_ink).map_or(0, |i| i + 1);
    let right = placed[..ink]
        .last()
        .map_or(left, |(x, advance)| x + advance);
    let room = (edge - right).max(0);
    let shift = match align.unwrap_or_default() {
        Align::Left => 0,
        Align::Center => room / 2,
        Align::Right => room,
        Align::Justify if is_last => 0,
        Align::Justify => {
            // Text before a tab stays at its stop.
            let from = atoms.iter().rposition(|a| a.kind == Kind::Tab).unwrap_or(0);
            let spaces = |a: &&Atom| a.kind == Kind::Space;
            let count = atoms[from.min(ink)..ink].iter().filter(spaces).count() as i32;
            let mut before = 0;
            for i in from..atoms.len() {
                if count == 0 {
                    break;
                }
                let shift = |n: i32| (i64::from(room) * i64::from(n) / i64::from(count)) as i32;
                placed[i].0 += shift(before);
                if i < ink && atoms[i].kind == Kind::Space {
                    placed[i].1 += shift(before + 1) - shift(before);
                    before += 1;
                }
            }
            0
        }
    };
    for (x, _) in placed {
        *x += shift;
    }
    shift
}

fn hangul(c: char) -> bool {
    matches!(c, '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7A3}')
}

/// Whether the character at `i` may reach past the edge, as one mark after Korean text does.
// shortcut: `overflowPunct` is not read, use it when a document turns this off
fn may_hang(text: &str, i: usize) -> bool {
    text[i..].starts_with(['.', ',', '?', '!', ':', ';'])
        && text[..i].chars().next_back().is_some_and(hangul)
}

/// Offsets at which a line may start. Korean words are kept whole, as Word does by default,
/// unless `in_words` is set.
/// Between Korean and Latin text a line may end, as in LibreOffice, but not after the slash of `a/b`.
fn breaks(text: &str, in_words: bool) -> Vec<usize> {
    let in_word = |i: usize| {
        let (Some(a), Some(b)) = (text[..i].chars().next_back(), text[i..].chars().next()) else {
            return false;
        };
        (!in_words && hangul(a) && hangul(b)) || (a == '/' && b.is_ascii_alphanumeric())
    };
    let segmenter = LineSegmenter::new_for_non_complex_scripts(Default::default());
    segmenter
        .segment_str(text)
        .filter(|i| !in_word(*i))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::NodeId;

    /// Lays out 10 pt text without any font: a Korean character is 1000 wide, any other 500.
    fn lines(text: &str, width: i32, format: ParagraphFormat) -> Vec<Line> {
        let p = Paragraph {
            id: NodeId(1),
            style: None,
            inlines: vec![Inline::Text {
                text: text.into(),
                format: RunFormat::default(),
            }],
            source: 0..0,
            parent: 0,
            ends_section: false,
            format,
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let numbers = Numbers::default();
        paragraph(
            &p,
            &Styles::default(),
            width,
            false,
            numbers,
            &[],
            &mut fonts,
        )
    }

    fn cut<'a>(text: &'a str, lines: &[Line]) -> Vec<&'a str> {
        lines.iter().map(|l| &text[l.range.clone()]).collect()
    }

    #[test]
    fn lines_break_between_words() {
        for (text, width, expected) in [
            ("ab cd ef", 2500, vec!["ab cd ", "ef"]),
            ("가나 다라마", 4000, vec!["가나 ", "다라마"]),
            ("가나다라마", 2000, vec!["가나", "다라", "마"]),
            ("가나, 다", 2500, vec!["가나, ", "다"]),
            // One mark may hang over the edge after Korean text, but not after other text.
            ("가 가나. 다", 3500, vec!["가 가나. ", "다"]),
            ("a bc. d", 2000, vec!["a ", "bc. ", "d"]),
            ("가 12나다", 3500, vec!["가 12", "나다"]),
            ("a bc/de", 2500, vec!["a ", "bc/de"]),
            ("漢字漢字", 3000, vec!["漢字漢", "字"]),
            ("a\nb\n", 9000, vec!["a\n", "b\n", ""]),
            ("", 1000, vec![""]),
            // Narrower than any character.
            ("가나", 0, vec!["가", "나"]),
        ] {
            let lines = lines(text, width, ParagraphFormat::default());
            assert_eq!(cut(text, &lines), expected, "{text:?}");
        }
        let in_words = ParagraphFormat {
            break_words: Some(true),
            ..ParagraphFormat::default()
        };
        let text = "가나 다라마 abc";
        assert_eq!(
            cut(text, &lines(text, 4000, in_words)),
            ["가나 다", "라마 abc"]
        );
    }

    #[test]
    fn lines_go_next_to_pictures_or_below_them() {
        let area = |left, right| Area {
            left,
            right,
            top: 0,
            bottom: 1500,
            widest: false,
        };
        // Lines are 1300 high, so the second one still touches the picture.
        assert_eq!(
            room(&[area(0, 10000)], 1300, 1300, 20000),
            (0, vec![(10000, 20000)])
        );
        assert_eq!(
            room(&[area(12000, 20000)], 0, 1300, 20000),
            (0, vec![(0, 12000)])
        );
        assert_eq!(
            room(&[area(0, 10000)], 1500, 1300, 20000),
            (0, vec![(0, 20000)])
        );
        // Too little room is left on either side.
        assert_eq!(
            room(&[area(5000, 15000)], 0, 1300, 20000),
            (1500, vec![(0, 20000)])
        );
        let middle = area(8000, 11000);
        assert_eq!(
            room(&[middle], 0, 1300, 20000),
            (0, vec![(0, 8000), (11000, 20000)])
        );
        let widest = Area {
            widest: true,
            ..middle
        };
        assert_eq!(room(&[widest], 0, 1300, 20000), (0, vec![(11000, 20000)]));

        let p = Paragraph {
            id: NodeId(1),
            style: None,
            inlines: vec![Inline::Text {
                text: "aaaa ".repeat(16),
                format: RunFormat::default(),
            }],
            source: 0..0,
            parent: 0,
            ends_section: false,
            format: ParagraphFormat::default(),
        };
        let starts = |area| {
            let mut fonts = Fonts::new(fontdb::Database::new());
            let styles = Styles::default();
            let numbers = Numbers::default();
            let lines = paragraph(&p, &styles, 20000, false, numbers, &[area], &mut fonts);
            let place = |l: &Line| (l.skip, l.x(l.range.start), l.range.len());
            lines.iter().map(place).collect::<Vec<_>>()
        };
        assert_eq!(
            starts(area(0, 10000)),
            [(0, 10000, 20), (0, 10000, 20), (0, 0, 40)]
        );
        assert_eq!(starts(area(0, 15000)), [(1500, 0, 40), (0, 0, 40)]);
        // Three words go on each side.
        assert_eq!(
            starts(area(8000, 12000)),
            [(0, 0, 30), (0, 0, 30), (0, 0, 20)]
        );
        let mut fonts = Fonts::new(fontdb::Database::new());
        let areas = [area(8000, 12000)];
        let lines = paragraph(
            &p,
            &Styles::default(),
            20000,
            false,
            Numbers::default(),
            &areas,
            &mut fonts,
        );
        assert_eq!((lines[0].x(14), lines[0].x(15)), (7000, 12000));
        assert_eq!((lines[0].index_at(12100), lines[0].runs.len()), (15, 2));
    }

    #[test]
    fn only_the_height_of_the_text_keeps_off_pictures() {
        let image = Image {
            id: 5,
            shape: None,
            width: 2000,
            height: 20,
            crop: [0; 4],
            room: [0; 4],
            contour: Vec::new(),
            float: Some(model::Float {
                x: (model::Origin::Paragraph, model::Spot::Start),
                y: (model::Origin::Paragraph, model::Spot::Start),
                wrap: model::Wrap::Around([0; 4]),
            }),
            data: std::sync::Arc::from([]),
        };
        let styles = Styles {
            images: [(5, std::sync::Arc::new(image))].into(),
            ..Styles::default()
        };
        let start = |half_points, line_spacing| {
            let changes = CharFormat {
                half_points: Some(half_points),
                ..CharFormat::default()
            };
            let p = Paragraph {
                id: NodeId(1),
                style: None,
                inlines: vec![
                    Inline::Opaque {
                        source: 5..6,
                        kind: OpaqueKind::Object,
                    },
                    Inline::Text {
                        text: "a".into(),
                        format: RunFormat {
                            source: None,
                            changes,
                        },
                    },
                ],
                source: 0..0,
                parent: 0,
                ends_section: false,
                format: ParagraphFormat {
                    line_spacing,
                    ..ParagraphFormat::default()
                },
            };
            let area = Area {
                left: 0,
                right: 10000,
                top: 1400,
                bottom: 1500,
                widest: false,
            };
            let mut fonts = Fonts::new(fontdb::Database::new());
            let numbers = Numbers::default();
            let lines = paragraph(&p, &styles, 20000, false, numbers, &[area], &mut fonts);
            lines[0].x(0)
        };
        // Text of 10 pt is 1300 high, and what line spacing adds below it does not count.
        assert_eq!(start(20, None), 0);
        assert_eq!(start(20, Some(LineSpacing::Multiple(480))), 0);
        // Text of 20 pt counts, not only the lower place of the picture in front of it.
        assert_eq!(start(40, None), 10000);
    }

    #[test]
    fn lines_follow_indents_and_alignment() {
        let format = ParagraphFormat {
            indent_left: Some(200),
            indent_right: Some(100),
            first_line: Some(100),
            line_spacing: Some(LineSpacing::Multiple(480)),
            ..ParagraphFormat::default()
        };
        // Text runs from 1500 and then from 1000 to 4500.
        let text = "aa aa aa aa";
        let first = |align| {
            let align = Some(align);
            let lines = lines(
                text,
                5000,
                ParagraphFormat {
                    align,
                    ..format.clone()
                },
            );
            assert_eq!(cut(text, &lines), ["aa aa ", "aa aa"]);
            let run = |l: &Line| (l.runs[0].x, l.runs[0].width);
            (run(&lines[0]), run(&lines[1]))
        };
        assert_eq!(first(Align::Left), ((1500, 3000), (1000, 2500)));
        assert_eq!(first(Align::Right), ((2000, 3000), (2000, 2500)));
        assert_eq!(first(Align::Center), ((1750, 3000), (1500, 2500)));
        // The space takes up the room, except in the last line.
        assert_eq!(first(Align::Justify), ((1500, 3500), (1000, 2500)));

        let line = &lines("a", 5000, format)[0];
        assert_eq!((line.height, line.baseline), (2600, 1000));
        let exact = ParagraphFormat {
            line_spacing: Some(LineSpacing::Exactly(300)),
            ..ParagraphFormat::default()
        };
        let line = &lines("a", 5000, exact)[0];
        assert_eq!((line.height, line.baseline), (1500, 1200));
        let tab = &lines("a\tb", 9000, ParagraphFormat::default())[0];
        assert_eq!(tab.runs[0].width, TAB + 500);
    }

    #[test]
    fn tabs_go_to_the_stops_of_the_paragraph() {
        let place = |text: &str, stops: &[(i32, TabAlign)], left, first| {
            let stops = stops.iter().map(|(at, align)| TabStop {
                at: *at,
                align: *align,
                leader: None,
            });
            let format = ParagraphFormat {
                tabs: stops.collect(),
                indent_left: Some(left),
                first_line: Some(first),
                ..ParagraphFormat::default()
            };
            let lines = lines(text, 10000, format);
            assert_eq!(lines.len(), 1, "{text}");
            lines[0].x(text.rfind('\t').unwrap() + 1)
        };
        use TabAlign::{Center, Clear, Decimal, Left, Right};
        assert_eq!(place("a\tbc", &[(400, Left)], 0, 0), 2000);
        assert_eq!(place("a\tbc", &[(1000, Center)], 0, 0), 4500);
        assert_eq!(place("a\tbc", &[(1000, Right)], 0, 0), 4000);
        assert_eq!(place("a\tb.cd", &[(1000, Decimal)], 0, 0), 4500);
        // The text goes on where the tab has no room, and the default stops follow the last one.
        assert_eq!(place("abc\tdefg", &[(400, Right)], 0, 0), 1500);
        assert_eq!(place("a\tb\tc", &[(400, Left)], 0, 0), 3600);
        assert_eq!(place("a\tb", &[(400, Clear)], 0, 0), 3600);
        // A stop outside of the margin.
        assert_eq!(place("a\tbc", &[(2100, Right)], 0, 0), 9000);
        // The first line hangs out.
        assert_eq!(place("a\tb", &[(900, Left)], 500, -500), 2500);
    }

    #[test]
    fn characters_are_stretched_and_spaced() {
        let widths = |stretch, letter_spacing| {
            let changes = CharFormat {
                stretch,
                letter_spacing,
                ..CharFormat::default()
            };
            let format = RunFormat {
                source: None,
                changes,
            };
            let mut shaped = Shaped::default();
            let mut fonts = Fonts::new(fontdb::Database::new());
            shaped.text("가a\t", 0, &format.changes, &mut fonts);
            let widths = shaped.atoms.iter().map(|a| a.advance);
            widths.collect::<Vec<_>>()
        };
        assert_eq!(widths(None, None)[..2], [1000, 500]);
        assert_eq!(widths(Some(80), None)[..2], [800, 400]);
        assert_eq!(widths(None, Some(20))[..2], [1100, 600]);
        // The spacing is not stretched.
        assert_eq!(widths(Some(80), Some(-20))[..2], [700, 300]);
        // Characters never go backwards.
        assert_eq!(widths(None, Some(i32::MIN))[..2], [0, 0]);
    }

    #[test]
    fn spaces_of_hangul_are_half_as_wide_as_the_text_is_high() {
        let widths = |half_spaces, stretch| {
            let format = CharFormat {
                half_spaces,
                stretch,
                ..CharFormat::default()
            };
            let mut shaped = Shaped::default();
            let mut fonts = Fonts::new(fontdb::Database::new());
            // Without a font, spaces in Korean text are as wide as its characters.
            shaped.shape("가 \u{3000}", 7, &format, None, true, &mut fonts);
            let widths = shaped.atoms.iter().map(|a| a.advance);
            widths.collect::<Vec<_>>()
        };
        assert_eq!(widths(None, None), [1000, 1000, 1000]);
        assert_eq!(widths(Some(true), None), [1000, 500, 1000]);
        assert_eq!(widths(Some(true), Some(80)), [800, 400, 800]);
    }

    #[test]
    fn superscripts_are_small_and_keep_the_height_of_the_line() {
        let run = |script| {
            let format = CharFormat {
                script,
                ..CharFormat::default()
            };
            let mut shaped = Shaped::default();
            let run = shaped.run(&format, None);
            let run = &shaped.runs[run];
            (run.size, run.rise, run.ascent, run.descent)
        };
        assert_eq!(run(None), (1000, 0, 1000, 300));
        assert_eq!(run(Some(Script::Normal)), run(None));
        assert_eq!(run(Some(Script::Super)), (580, 420, 1000, 300));
        assert_eq!(run(Some(Script::Sub)), (580, -126, 1000, 300));
    }

    #[test]
    fn labels_stand_in_front_of_the_first_line() {
        let place = |text: &str, label: &str, align, gap, format: ParagraphFormat| {
            let label = Label {
                text: label.into(),
                format: CharFormat::default(),
                align,
                gap,
                hangs: matches!(gap, Gap::Percent(_)),
            };
            let p = Paragraph {
                id: NodeId(1),
                style: None,
                inlines: vec![Inline::Text {
                    text: text.into(),
                    format: RunFormat::default(),
                }],
                source: 0..0,
                parent: 0,
                ends_section: false,
                format,
            };
            let mut fonts = Fonts::new(fontdb::Database::new());
            let styles = Styles::default();
            let numbers = Numbers {
                label: Some(&label),
                fields: None,
            };
            let lines = paragraph(&p, &styles, 6000, false, numbers, &[], &mut fonts);
            let starts = lines.iter().map(|l| l.x(l.range.start));
            (lines[0].runs[0].x, starts.collect::<Vec<_>>())
        };
        // The first line starts at 1000, the others at 3000.
        let hanging = ParagraphFormat {
            indent_left: Some(600),
            first_line: Some(-400),
            ..ParagraphFormat::default()
        };
        let text = "aaaa bbbb";
        let left = Align::Left;
        assert_eq!(
            place(text, "1.", left, Gap::Tab, hanging.clone()),
            (1000, vec![3000, 3000])
        );
        // A label past the indent goes on to the next tab stop.
        assert_eq!(
            place("a", "10000.", left, Gap::Tab, hanging.clone()),
            (1000, vec![7200])
        );
        assert_eq!(
            place("a", "1.", left, Gap::Space, hanging.clone()),
            (1000, vec![2500])
        );
        assert_eq!(
            place("a", "1.", Align::Right, Gap::Nothing, hanging.clone()),
            (0, vec![1000])
        );
        // The other lines follow the text of the first.
        let plain = ParagraphFormat::default();
        assert_eq!(
            place("aaaa bbbbb", "1.", left, Gap::Percent(50), plain.clone()),
            (0, vec![1500, 1500])
        );
        let centered = ParagraphFormat {
            align: Some(Align::Center),
            ..ParagraphFormat::default()
        };
        // Both move together.
        assert_eq!(
            place("a", "1.", left, Gap::Nothing, centered.clone()),
            (2250, vec![3250])
        );
        assert_eq!(
            place("", "1.", left, Gap::Nothing, centered.clone()),
            (2500, vec![3500])
        );
    }

    #[test]
    fn the_end_of_a_cell_gets_no_multiple_of_east_asian_room() {
        let run = Run {
            face: None,
            size: 1000,
            embolden: false,
            slant: false,
            stretch: 100,
            rise: 0,
            color: 0,
            underline: false,
            strike: false,
            ascent: 1300,
            descent: 200,
            more: 300,
            image: None,
            text: Vec::new(),
        };
        let shaped = Shaped {
            runs: vec![run],
            ..Shaped::default()
        };
        // Half of 1500 is added below the text, but only half of 1200 in the last line of a cell.
        let height = |v| shaped.height(&[], &[], 0, Some(LineSpacing::Multiple(v)));
        assert_eq!(height(360), (1300, 2250, 750, 150));
        assert_eq!(height(240), (1300, 1500, 0, 0));
    }

    #[test]
    fn line_spacing_does_not_multiply_images() {
        let mut image = Image {
            id: 5,
            shape: None,
            width: 2000,
            height: 2000,
            crop: [0; 4],
            room: [0; 4],
            contour: Vec::new(),
            float: None,
            data: Arc::from([]),
        };
        let height = |image: &Image, text: &str, profile| {
            let p = Paragraph {
                id: NodeId(1),
                style: None,
                inlines: vec![
                    Inline::Text {
                        text: text.into(),
                        format: RunFormat::default(),
                    },
                    Inline::Opaque {
                        source: 5..6,
                        kind: OpaqueKind::Object,
                    },
                ],
                source: 0..9,
                parent: 0,
                ends_section: false,
                format: ParagraphFormat {
                    line_spacing: Some(LineSpacing::Multiple(480)),
                    ..ParagraphFormat::default()
                },
            };
            let styles = Styles {
                profile,
                images: [(5, Arc::new(image.clone()))].into(),
                ..Styles::default()
            };
            let mut fonts = Fonts::new(fontdb::Database::new());
            let numbers = Numbers::default();
            paragraph(&p, &styles, 60000, false, numbers, &[], &mut fonts)[0].height
        };
        // The image is 10000 high and the text has a size of 1000.
        assert_eq!(height(&image, "", Profile::Word), 11000);
        assert_eq!(height(&image, "a", Profile::Word), 10300 + 1300);
        assert_eq!(height(&image, "a", Profile::Hwp), 11000);
        image.room = [100, 0, 200, 0];
        assert_eq!(height(&image, "a", Profile::Hwp), 12500);
    }

    #[test]
    fn carets_are_found_where_they_are_drawn() {
        for align in [Align::Left, Align::Center, Align::Right, Align::Justify] {
            let format = ParagraphFormat {
                align: Some(align),
                ..ParagraphFormat::default()
            };
            let lines = lines("가 b\tc 가나\n", 5000, format);
            for line in &lines {
                for (at, x) in &line.stops {
                    assert_eq!((line.x(*at), line.index_at(*x)), (*x, *at), "{align:?}");
                }
            }
            // A click past the end stays in front of the line break.
            let broken = &lines[lines.len() - 2];
            assert_eq!(broken.index_at(9000), broken.range.end - 1);
        }
        let empty = |align| {
            let align = Some(align);
            let format = ParagraphFormat {
                align,
                ..ParagraphFormat::default()
            };
            lines("", 5000, format)[0].x(0)
        };
        assert_eq!(
            [Align::Left, Align::Center, Align::Right].map(empty),
            [0, 2500, 5000]
        );
    }

    #[test]
    fn installed_fonts_shape_text() {
        let mut fonts = Fonts::system();
        let Some(id) = fonts.find("맑은 고딕", true, false, false) else {
            // Nothing to check on a computer without Korean fonts.
            return;
        };
        let face = fonts.face(id);
        let buffer = face.shape("한글", 1000);
        assert_eq!(buffer.glyph_infos().len(), 2);
        let widths = buffer.glyph_positions().iter().map(|p| p.x_advance);
        assert!(widths.into_iter().all(|w| (500..=1200).contains(&w)));
        let (ascent, descent) = face.extents(1000);
        assert!(ascent > 500 && descent > 0);
    }
}
