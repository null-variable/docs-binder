//! Places equations written in the script of Hangul's equation editor. Lengths grow with the text
//! size and are given in percent of it.

use std::iter::Peekable;

use model::Equation;

use crate::{
    Glyph, GlyphRun, Line,
    fonts::{FaceId, Fonts},
    pages::Item,
};

/// Height of text above and below its baseline. With these an equation of one line with a
/// superscript is as high as Hangul stores it.
const ASCENT: i32 = 74;
const DESCENT: i32 = 13;
/// Where fraction bars and the middle of tall signs are.
const AXIS: i32 = 25;
const SCRIPT: i32 = 65;
/// Deeper groups are left out, so that damaged files cannot exhaust the stack.
const MAX_DEPTH: usize = 40;
const MAX_TOKENS: usize = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    /// Letters, which may be a command.
    Word(String),
    /// Shown as it is.
    Plain(String),
    Sign(char),
}

/// With whether a space is in front.
fn tokens(script: &str) -> Vec<(Token, bool)> {
    let mut out = Vec::new();
    let mut chars = script.chars().peekable();
    let mut is_apart = true;
    while let Some(c) = chars.next() {
        if out.len() == MAX_TOKENS {
            break;
        }
        let token = match c {
            _ if c.is_whitespace() => {
                is_apart = true;
                continue;
            }
            '{' => Token::Open,
            '}' => Token::Close,
            '"' => Token::Plain(chars.by_ref().take_while(|c| *c != '"').collect()),
            'a'..='z' | 'A'..='Z' => Token::Word(more(c, &mut chars, |c| c.is_ascii_alphabetic())),
            '0'..='9' => Token::Plain(more(c, &mut chars, |c| c.is_ascii_digit() || c == '.')),
            _ => {
                let joined = match (c, chars.peek()) {
                    ('<', Some('=')) => Some('≤'),
                    ('>', Some('=')) => Some('≥'),
                    ('!', Some('=')) => Some('≠'),
                    ('=', Some('=')) => Some('≡'),
                    ('-', Some('>')) => Some('→'),
                    ('+', Some('-')) => Some('±'),
                    ('-', Some('+')) => Some('∓'),
                    _ => None,
                };
                if joined.is_some() {
                    chars.next();
                }
                Token::Sign(joined.unwrap_or(match c {
                    '-' => '−',
                    '*' => '∗',
                    '\'' => '′',
                    c => c,
                }))
            }
        };
        out.push((token, is_apart));
        is_apart = false;
    }
    out
}

fn more(
    first: char,
    chars: &mut Peekable<std::str::Chars>,
    is_part: impl Fn(char) -> bool,
) -> String {
    let mut out = String::from(first);
    while let Some(c) = chars.next_if(|c| is_part(*c)) {
        out.push(c);
    }
    out
}

/// The sign a word stands for. Greek letters depend on the case of the first letter.
fn symbol(word: &str) -> Option<char> {
    const GREEK: [(&str, char, char); 24] = [
        ("alpha", 'α', 'Α'),
        ("beta", 'β', 'Β'),
        ("gamma", 'γ', 'Γ'),
        ("delta", 'δ', 'Δ'),
        ("epsilon", 'ε', 'Ε'),
        ("zeta", 'ζ', 'Ζ'),
        ("eta", 'η', 'Η'),
        ("theta", 'θ', 'Θ'),
        ("iota", 'ι', 'Ι'),
        ("kappa", 'κ', 'Κ'),
        ("lambda", 'λ', 'Λ'),
        ("mu", 'μ', 'Μ'),
        ("nu", 'ν', 'Ν'),
        ("xi", 'ξ', 'Ξ'),
        ("omicron", 'ο', 'Ο'),
        ("pi", 'π', 'Π'),
        ("rho", 'ρ', 'Ρ'),
        ("sigma", 'σ', 'Σ'),
        ("tau", 'τ', 'Τ'),
        ("upsilon", 'υ', 'Υ'),
        ("phi", 'φ', 'Φ'),
        ("chi", 'χ', 'Χ'),
        ("psi", 'ψ', 'Ψ'),
        ("omega", 'ω', 'Ω'),
    ];
    let lower = word.to_ascii_lowercase();
    if let Some((_, small, large)) = GREEK.iter().find(|(name, ..)| *name == lower) {
        let is_large = word.starts_with(|c: char| c.is_ascii_uppercase());
        return Some(if is_large { *large } else { *small });
    }
    Some(match lower.as_str() {
        "times" => '×',
        "div" | "divide" => '÷',
        "cdot" => '·',
        "circ" => '∘',
        "bullet" => '•',
        "pm" | "plusminus" => '±',
        "mp" | "minusplus" => '∓',
        "leq" | "le" => '≤',
        "geq" | "ge" => '≥',
        "neq" | "ne" => '≠',
        "equiv" => '≡',
        "approx" => '≈',
        "sim" => '∼',
        "cong" => '≅',
        "propto" => '∝',
        "inf" | "infty" | "infinity" => '∞',
        "partial" => '∂',
        "nabla" => '∇',
        "in" => '∈',
        "ni" | "owns" => '∋',
        "notin" => '∉',
        "subset" => '⊂',
        "supset" | "superset" => '⊃',
        "subseteq" => '⊆',
        "supseteq" => '⊇',
        "cup" => '∪',
        "cap" => '∩',
        "emptyset" => '∅',
        "forall" => '∀',
        "exist" | "exists" => '∃',
        "therefore" => '∴',
        "because" => '∵',
        "angle" => '∠',
        "triangle" => '△',
        "bot" => '⊥',
        "wedge" => '∧',
        "vee" => '∨',
        "lnot" => '¬',
        "oplus" => '⊕',
        "otimes" => '⊗',
        "cdots" => '⋯',
        "ldots" => '…',
        "vdots" => '⋮',
        "ddots" => '⋱',
        "prime" => '′',
        "deg" => '°',
        "hbar" => 'ℏ',
        "rarrow" | "rightarrow" => '→',
        "larrow" | "leftarrow" => '←',
        "uparrow" => '↑',
        "downarrow" => '↓',
        "lrarrow" | "leftrightarrow" => '↔',
        _ => return None,
    })
}

/// Large signs, and whether their limits stand above and below instead of beside them.
fn operator(word: &str) -> Option<(&'static str, bool)> {
    Some(match word.to_ascii_lowercase().as_str() {
        "sum" => ("∑", true),
        "prod" => ("∏", true),
        "union" => ("∪", true),
        "inter" => ("∩", true),
        "int" => ("∫", false),
        "dint" => ("∫∫", false),
        "tint" => ("∫∫∫", false),
        "oint" => ("∮", false),
        _ => return None,
    })
}

/// Names that are not in italics.
fn is_function(word: &str) -> bool {
    const NAMES: [&str; 25] = [
        "sin", "cos", "tan", "cot", "sec", "csc", "cosec", "arcsin", "arccos", "arctan", "sinh",
        "cosh", "tanh", "coth", "log", "ln", "lg", "exp", "max", "min", "det", "gcd", "mod", "if",
        "for",
    ];
    NAMES.contains(&word)
}

#[derive(Debug, Clone, Copy)]
struct Look {
    size: i32,
    is_italic: bool,
    is_bold: bool,
}

impl Look {
    fn part(self, percent: i32) -> i32 {
        self.size * percent / 100
    }

    fn sized(self, percent: i32) -> Self {
        let size = self.part(percent).max(1);
        Self { size, ..self }
    }

    fn upright(self) -> Self {
        Self {
            is_italic: false,
            ..self
        }
    }
}

/// A part of an equation, placed from where its baseline starts.
#[derive(Debug, Clone, Default)]
struct Piece {
    width: i32,
    ascent: i32,
    descent: i32,
    runs: Vec<GlyphRun>,
    /// Left edge, height of the top above the baseline, width and thickness.
    bars: Vec<(i32, i32, i32, i32)>,
    /// Scripts stand above and below it.
    has_limits: bool,
}

impl Piece {
    fn space(width: i32) -> Self {
        Self {
            width,
            ..Self::default()
        }
    }

    /// Draws `other` over this, moved to the right and up. The width stays.
    fn put(&mut self, other: Piece, x: i32, up: i32) {
        self.ascent = self.ascent.max(other.ascent + up);
        self.descent = self.descent.max(other.descent - up);
        for mut run in other.runs {
            run.x += x;
            run.rise += up;
            run.glyphs.iter_mut().for_each(|g| g.x += x);
            self.runs.push(run);
        }
        let bars = other.bars.into_iter();
        self.bars
            .extend(bars.map(|(left, top, w, h)| (left + x, top + up, w, h)));
    }

    /// Adds `other` to the right.
    fn push(&mut self, other: Piece) {
        let (x, width) = (self.width, other.width);
        self.put(other, x, 0);
        self.width += width;
    }
}

struct Layout<'a> {
    tokens: Vec<(Token, bool)>,
    at: usize,
    depth: usize,
    color: u32,
    fonts: &'a mut Fonts,
}

impl Layout<'_> {
    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.at)?.0.clone();
        self.at += 1;
        Some(token)
    }

    /// The next word in small letters, if it is one.
    fn word(&self) -> Option<String> {
        match self.tokens.get(self.at) {
            Some((Token::Word(word), _)) => Some(word.to_ascii_lowercase()),
            _ => None,
        }
    }

    fn takes(&mut self, token: &Token) -> bool {
        let is_next = self.tokens.get(self.at).is_some_and(|(t, _)| t == token);
        self.at += usize::from(is_next);
        is_next
    }

    fn ends(&self) -> bool {
        match self.tokens.get(self.at) {
            None | Some((Token::Close | Token::Sign('&' | '#'), _)) => true,
            _ => self.word().as_deref() == Some("right"),
        }
    }

    fn text(&mut self, text: &str, look: Look) -> Piece {
        let mut piece = Piece {
            ascent: look.part(ASCENT),
            descent: look.part(DESCENT),
            ..Piece::default()
        };
        let (bold, italic) = (look.is_bold, look.is_italic);
        // The equation fonts of Hangul are not on other computers.
        let wanted = self.fonts.find("Times New Roman", false, bold, italic);
        let mut parts: Vec<(Option<FaceId>, String)> = Vec::new();
        for c in text.chars() {
            let face = self.fonts.covering(wanted, c, bold, italic);
            match parts.last_mut() {
                Some((last, part)) if *last == face => part.push(c),
                _ => parts.push((face, c.into())),
            }
        }
        for (face, part) in parts {
            let start = piece.width;
            let mut glyphs = Vec::new();
            let mut is_synthetic = (false, false);
            if let Some(id) = face {
                let face = self.fonts.face(id);
                is_synthetic = (bold && !face.is_bold, italic && !face.is_italic);
                let buffer = face.shape(&part, look.size);
                for (info, position) in buffer.glyph_infos().iter().zip(buffer.glyph_positions()) {
                    glyphs.push(Glyph {
                        id: info.glyph_id,
                        x: piece.width + position.x_offset,
                        y: position.y_offset,
                        at: 0,
                    });
                    piece.width += position.x_advance;
                }
            } else {
                piece.width += part.chars().count() as i32 * look.size / 2;
            }
            piece.runs.push(GlyphRun {
                face,
                size: look.size,
                embolden: is_synthetic.0,
                slant: is_synthetic.1,
                stretch: 100,
                rise: 0,
                color: self.color,
                underline: false,
                strike: false,
                x: start,
                width: piece.width - start,
                glyphs,
                image: None,
                text: Vec::new(),
            });
        }
        piece
    }

    /// How far the drawn part of a sign reaches above and below its baseline.
    fn ink(&self, piece: &Piece) -> (i32, i32) {
        let run = piece.runs.first();
        let ink = run.and_then(|run| {
            let face = self.fonts.face(run.face?);
            face.ink(run.glyphs.first()?.id, run.size)
        });
        let ink = ink.filter(|(top, bottom)| top + bottom > 0);
        ink.unwrap_or((piece.ascent.max(1), piece.descent))
    }

    /// A sign drawn from `top` above the baseline to `bottom` below it, no wider than usual.
    fn tall(&mut self, sign: char, look: Look, top: i32, bottom: i32) -> Piece {
        let look = look.upright();
        let mut buffer = [0; 4];
        let sign = &*sign.encode_utf8(&mut buffer);
        let plain = self.text(sign, look);
        let (above, below) = self.ink(&plain);
        let percent = i64::from(top + bottom) * 100 / i64::from(above + below);
        let percent = percent.clamp(100, 5_000) as i32;
        let mut piece = self.text(sign, look.sized(percent));
        let (above, below) = self.ink(&piece);
        // Signs that grow keep most of their width and get a little wider.
        let stretch = (100 + (percent - 100) / 4) * 100 / percent;
        piece.width = piece.width * stretch / 100;
        for run in &mut piece.runs {
            run.stretch = stretch as u32;
            run.width = piece.width;
            run.glyphs
                .iter_mut()
                .for_each(|g| g.x = g.x * stretch / 100);
        }
        // Its middle goes to the middle of what it stands next to.
        let up = (top - bottom - above + below) / 2;
        (piece.ascent, piece.descent) = (above, below);
        let mut out = Piece::space(piece.width);
        out.put(piece, 0, up);
        out
    }

    /// A sign that needs no command.
    fn sign(&mut self, c: char, look: Look) -> Piece {
        match c {
            '~' => return Piece::space(look.part(50)),
            '`' => return Piece::space(look.part(25)),
            _ => {}
        }
        let mut buffer = [0; 4];
        let is_italic = look.is_italic && matches!(c, 'α'..='ω');
        let sign = self.text(c.encode_utf8(&mut buffer), Look { is_italic, ..look });
        let is_wide = matches!(c,
            '+' | '−' | '=' | '<' | '>' | '±' | '∓' | '×' | '÷' | '←'..='↔' | '∈'..='∋' | '∝' | '∼'
            | '≅' | '≈' | '≠'..='≥' | '⊂'..='⊇');
        if !is_wide {
            return sign;
        }
        let gap = look.part(18);
        let mut out = Piece::space(gap);
        out.push(sign);
        out.width += gap;
        out
    }

    /// What stands in cells between `&` and `#`, up to the end of the group.
    fn grid(&mut self, look: Look) -> Vec<Vec<Piece>> {
        let mut rows = vec![Vec::new()];
        loop {
            let cell = self.sequence(look);
            if let Some(row) = rows.last_mut() {
                row.push(cell);
            }
            if self.takes(&Token::Sign('#')) {
                rows.push(Vec::new());
            } else if !self.takes(&Token::Sign('&')) {
                return rows;
            }
        }
    }

    /// Puts rows below each other. `aligned` is how much of the free room goes to the left, in percent.
    fn stack(rows: Vec<Vec<Piece>>, look: Look, aligned: i32, gap: i32) -> Piece {
        if rows.len() == 1 && rows[0].len() == 1 {
            return rows.into_iter().flatten().next().unwrap_or_default();
        }
        let count = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; count];
        for row in &rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = cell.width.max(*width);
            }
        }
        let leading = look.part(25);
        // Also an empty row has the height of text.
        let sizes: Vec<(i32, i32)> = rows
            .iter()
            .map(|row| {
                let above = row.iter().map(|c| c.ascent).max().unwrap_or(0);
                let below = row.iter().map(|c| c.descent).max().unwrap_or(0);
                (above.max(look.part(ASCENT)), below.max(look.part(DESCENT)))
            })
            .collect();
        let height: i32 = sizes.iter().map(|(a, b)| a + b).sum();
        let height = height + leading * (rows.len() as i32 - 1);
        let mut top = height / 2 + look.part(AXIS);
        let all = widths.iter().sum::<i32>() + gap * (count as i32 - 1).max(0);
        let mut out = Piece::space(all);
        for (row, (above, below)) in rows.into_iter().zip(sizes) {
            let mut x = 0;
            for (cell, width) in row.into_iter().zip(&widths) {
                let free = (width - cell.width) * aligned / 100;
                out.put(cell, x + free, top - above);
                x += width + gap;
            }
            top -= above + below + leading;
        }
        out
    }

    fn fraction(above: Piece, below: Piece, look: Look, has_bar: bool) -> Piece {
        let (gap, thickness, side) = (look.part(12), look.part(5).max(1), look.part(8));
        let width = above.width.max(below.width) + 2 * side;
        let axis = look.part(AXIS);
        let mut out = Piece::space(width);
        if has_bar {
            let bar = (side / 2, axis + thickness / 2, width - side, thickness);
            out.bars.push(bar);
        }
        let (x, up) = ((width - above.width) / 2, axis + gap + above.descent);
        out.put(above, x, up);
        let (x, down) = ((width - below.width) / 2, gap - axis + below.ascent);
        out.put(below, x, -down);
        out
    }

    /// Terms next to each other, up to the end of the group or cell.
    fn sequence(&mut self, mut look: Look) -> Piece {
        // With whether it is apart from the one before, and whether it is a group.
        let mut pieces: Vec<(Piece, bool, bool)> = Vec::new();
        while !self.ends() {
            let (token, is_apart) = &self.tokens[self.at];
            let (is_apart, is_group) = (*is_apart, *token == Token::Open);
            let word = self.word().unwrap_or_default();
            match word.as_str() {
                "rm" => look.is_italic = false,
                "it" => look.is_italic = true,
                "bold" => look.is_bold = true,
                "over" | "atop" => {
                    self.at += 1;
                    // All that is written without a space goes above, but a group goes alone.
                    let from = match pieces.last() {
                        Some((_, _, true)) => pieces.len() - 1,
                        _ => {
                            let found = pieces
                                .iter()
                                .rposition(|(_, apart, group)| *apart || *group);
                            found.unwrap_or(0)
                        }
                    };
                    let mut above = Piece::default();
                    let before = pieces.get(from).is_none_or(|p| p.1);
                    for (piece, ..) in pieces.drain(from.min(pieces.len())..) {
                        above.push(piece);
                    }
                    let below = self.operand(look);
                    let piece = Self::fraction(above, below, look, word == "over");
                    pieces.push((piece, before, true));
                    continue;
                }
                _ => {
                    let term = self.term(look);
                    pieces.push((term, is_apart, is_group));
                    continue;
                }
            }
            self.at += 1;
        }
        let mut out = Piece::default();
        for (piece, ..) in pieces {
            out.push(piece);
        }
        out
    }

    /// What a command applies to: a group, or all up to the next space.
    fn operand(&mut self, look: Look) -> Piece {
        let is_group = matches!(self.tokens.get(self.at), Some((Token::Open, _)));
        let mut out = Piece::default();
        while !self.ends() {
            out.push(self.term(look));
            let is_apart = self.tokens.get(self.at).is_none_or(|(_, apart)| *apart);
            let is_over = matches!(self.word().as_deref(), Some("over" | "atop"));
            if is_group || is_apart || is_over {
                break;
            }
        }
        out
    }

    /// A part with its scripts.
    fn term(&mut self, look: Look) -> Piece {
        let base = self.atom(look);
        let (mut above, mut below) = (None, None);
        loop {
            let word = self.word();
            let place = match (self.tokens.get(self.at), word.as_deref()) {
                (Some((Token::Sign('^'), _)), _) | (_, Some("sup")) => &mut above,
                (Some((Token::Sign('_'), _)), _) | (_, Some("sub")) => &mut below,
                _ => break,
            };
            if place.is_some() {
                break;
            }
            self.at += 1;
            *place = Some(match self.ends() {
                true => Piece::default(),
                false => self.atom(look.sized(SCRIPT)),
            });
        }
        if above.is_none() && below.is_none() {
            return base;
        }
        let mut out = base;
        if out.has_limits {
            let gap = look.part(8);
            let sides = [&above, &below].map(|s| s.as_ref().map_or(0, |s| s.width));
            let width = out.width.max(sides[0]).max(sides[1]);
            let (top, bottom, own) = (out.ascent, out.descent, out.width);
            let mut whole = Piece::space(width);
            whole.put(out, (width - own) / 2, 0);
            if let Some(s) = above {
                let (x, up) = ((width - s.width) / 2, top + gap + s.descent);
                whole.put(s, x, up);
            }
            if let Some(s) = below {
                let (x, down) = ((width - s.width) / 2, bottom + gap + s.ascent);
                whole.put(s, x, -down);
            }
            return whole;
        }
        let (x, mut width) = (out.width, out.width);
        // Next to what is higher than text they go to its corners.
        let up = look.part(55) + (out.ascent - look.part(ASCENT)).max(0);
        let down = look.part(18) + (out.descent - look.part(DESCENT)).max(0);
        for (script, up) in [(above, up), (below, -down)] {
            if let Some(script) = script {
                width = width.max(x + script.width);
                out.put(script, x, up);
            }
        }
        out.width = width;
        out
    }

    fn atom(&mut self, look: Look) -> Piece {
        if self.depth == MAX_DEPTH {
            self.at += 1;
            return Piece::default();
        }
        self.depth += 1;
        let piece = match self.next() {
            None | Some(Token::Close) => Piece::default(),
            Some(Token::Open) => {
                let rows = self.grid(look);
                self.takes(&Token::Close);
                Self::stack(rows, look, 0, 0)
            }
            Some(Token::Plain(text)) => self.text(&text, look.upright()),
            Some(Token::Sign(c)) => self.sign(c, look),
            Some(Token::Word(word)) => self.command(&word, look),
        };
        self.depth -= 1;
        piece
    }

    // shortcut: commands not listed here, such as LONGDIV or LADDER, show as letters, add them when a document uses them
    fn command(&mut self, word: &str, look: Look) -> Piece {
        if let Some((sign, has_limits)) = operator(word) {
            let look = look.upright().sized(150);
            let piece = self.text(sign, look);
            let (above, below) = self.ink(&piece);
            let up = look.part(AXIS) * 2 / 3 - (above - below) / 2;
            let mut out = Piece::space(piece.width);
            let (ascent, descent) = (above, below);
            let piece = Piece {
                ascent,
                descent,
                ..piece
            };
            out.put(piece, 0, up);
            out.has_limits = has_limits;
            return out;
        }
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "lim" => {
                let mut out = self.text(word, look.upright());
                out.has_limits = true;
                out
            }
            "sqrt" => {
                let inside = self.operand(look);
                self.root(None, inside, look)
            }
            "root" => {
                let degree = self.operand(look.sized(SCRIPT));
                if self.word().as_deref() != Some("of") {
                    return self.root(None, degree, look);
                }
                self.at += 1;
                let inside = self.operand(look);
                self.root(Some(degree), inside, look)
            }
            "left" => {
                let open = self.next();
                let inside = self.sequence(look);
                let close = match self.word().as_deref() {
                    Some("right") => {
                        self.at += 1;
                        self.next()
                    }
                    _ => None,
                };
                self.fenced([open, close], inside, look)
            }
            "matrix" | "pmatrix" | "bmatrix" | "dmatrix" | "cases" | "pile" | "lpile" | "rpile"
            | "eqalign" => {
                if !self.takes(&Token::Open) {
                    return self.text(word, look);
                }
                let rows = self.grid(look);
                self.takes(&Token::Close);
                let (aligned, gap) = match lower.as_str() {
                    "cases" => (0, look.size),
                    "lpile" | "eqalign" => (0, 0),
                    "rpile" => (100, 0),
                    _ => (50, look.size),
                };
                let inside = Self::stack(rows, look, aligned, gap);
                let ends = match lower.as_str() {
                    "pmatrix" => [Some('('), Some(')')],
                    "bmatrix" => [Some('['), Some(']')],
                    "dmatrix" => [Some('|'), Some('|')],
                    "cases" => [Some('{'), None],
                    _ => return inside,
                };
                self.fenced(ends.map(|c| c.map(Token::Sign)), inside, look)
            }
            "bar" | "overline" | "under" | "underline" => {
                let mut out = self.operand(look);
                let (gap, thickness) = (look.part(6), look.part(5).max(1));
                if lower.starts_with("under") {
                    out.bars.push((0, -out.descent - gap, out.width, thickness));
                    out.descent += gap + thickness;
                } else {
                    out.ascent += gap + thickness;
                    out.bars.push((0, out.ascent, out.width, thickness));
                }
                out
            }
            "hat" | "vec" | "tilde" | "dot" | "ddot" => {
                let mut out = self.operand(look);
                let sign = match lower.as_str() {
                    "hat" => "ˆ",
                    "vec" => "→",
                    "tilde" => "˜",
                    "dot" => "˙",
                    _ => "¨",
                };
                let mut sign = self.text(sign, look.upright().sized(80));
                (sign.ascent, sign.descent) = self.ink(&sign);
                let (x, up) = ((out.width - sign.width) / 2, out.ascent + sign.descent);
                out.put(sign, x, up);
                out
            }
            _ => match symbol(word) {
                Some(c) => self.sign(c, look),
                None if is_function(word) => {
                    let mut out = self.text(word, look.upright());
                    out.width += look.part(15);
                    out
                }
                None => self.text(word, look),
            },
        }
    }

    fn fenced(&mut self, ends: [Option<Token>; 2], inside: Piece, look: Look) -> Piece {
        let (top, bottom) = (inside.ascent, inside.descent);
        let [open, close] = ends.map(|end| {
            let sign = match end? {
                Token::Open => '{',
                Token::Close => '}',
                // A dot stands for no sign.
                Token::Sign('.') => return None,
                Token::Sign(c) => c,
                Token::Word(word) => match word.to_ascii_lowercase().as_str() {
                    "lbrace" => '{',
                    "rbrace" => '}',
                    "langle" => '⟨',
                    "rangle" => '⟩',
                    _ => return None,
                },
                Token::Plain(_) => return None,
            };
            Some(self.tall(sign, look, top, bottom))
        });
        let mut out = open.unwrap_or_default();
        out.push(inside);
        out.push(close.unwrap_or_default());
        out
    }

    fn root(&mut self, degree: Option<Piece>, inside: Piece, look: Look) -> Piece {
        let (gap, thickness) = (look.part(8), look.part(5).max(1));
        let top = inside.ascent + gap + thickness;
        let sign = self.tall('√', look, top, inside.descent);
        let mut out = Piece::default();
        if let Some(degree) = degree {
            // It stands over the short stroke of the sign.
            let x = (degree.width - sign.width / 2).max(0);
            let up = look.part(35).max((top - inside.descent) / 2) + degree.descent;
            out.width = x;
            out.put(degree, 0, up);
        }
        out.push(sign);
        out.bars
            .push((out.width, top, inside.width + gap, thickness));
        out.push(inside);
        out.width += gap;
        out.ascent = out.ascent.max(top);
        out
    }
}

fn lay_out(equation: &Equation, size: i32, fonts: &mut Fonts) -> Piece {
    let mut layout = Layout {
        tokens: tokens(&equation.script),
        at: 0,
        depth: 0,
        color: equation.color,
        fonts,
    };
    let look = Look {
        size,
        is_italic: true,
        is_bold: false,
    };
    let mut out = Piece::default();
    loop {
        let rows = layout.grid(look);
        out.push(Layout::stack(rows, look, 0, 0));
        // Goes on after an end without a start.
        if layout.next().is_none() {
            return out;
        }
    }
}

/// Draws an equation into the room that the document gives it.
pub(crate) fn items(
    equation: &Equation,
    (width, height): (i32, i32),
    fonts: &mut Fonts,
) -> Vec<Item> {
    let size = equation.size.clamp(100, 20_000) as i32;
    let mut piece = lay_out(equation, size, fonts);
    let part = |room: i32, whole: i32| f64::from(room) / f64::from(whole.max(1));
    let fit = part(width, piece.width).min(part(height, piece.ascent + piece.descent));
    // Other fonts than that of Hangul may need more room.
    if fit < 1. {
        let size = (f64::from(size) * fit) as i32;
        piece = lay_out(equation, size.max(1), fonts);
    }
    let baseline = (i64::from(height) * i64::from(equation.baseline.min(100)) / 100) as i32;
    let baseline = baseline.min(height - piece.descent).max(piece.ascent);
    let left = (width - piece.width).max(0) / 2;
    let mut items: Vec<_> = piece
        .bars
        .iter()
        .map(|(x, top, width, height)| Item::Rule {
            x: left + x,
            y: baseline - top,
            width: *width,
            height: *height,
            color: equation.color,
        })
        .collect();
    let line = Line {
        range: 0..0,
        height,
        baseline,
        spare: 0,
        cut: 0,
        skip: 0,
        ends_page: false,
        label: String::new(),
        runs: piece.runs,
        stops: Vec::new(),
        end: 0,
    };
    items.push(Item::Line {
        node: model::NodeId(0),
        x: left,
        y: 0,
        line: line.into(),
    });
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(script: &str) -> Piece {
        let equation = Equation {
            script: script.into(),
            size: 1000,
            color: 0,
            baseline: 85,
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        lay_out(&equation, 1000, &mut fonts)
    }

    /// How far the parts are above the baseline.
    fn rises(script: &str) -> Vec<i32> {
        placed(script).runs.iter().map(|r| r.rise).collect()
    }

    #[test]
    fn parts_go_above_and_below_each_other() {
        // Without fonts every character is half as wide as high.
        assert_eq!(placed("ab 12").width, 2000);
        assert_eq!(rises("a^2 _n"), [0, 550, -180]);
        assert_eq!(rises("a sup 2"), [0, 550]);
        for script in ["{1} over {2}", "1 over 2", "1over2"] {
            let piece = placed(script);
            assert_eq!(piece.bars.len(), 1, "{script}");
            assert!(piece.runs[0].rise > 0 && piece.runs[1].rise < 0, "{script}");
        }
        // Only what is written together goes over the bar.
        let rises = rises("x+2a over b+c");
        assert_eq!(rises.iter().filter(|r| **r > 0).count(), 4);
        assert_eq!(placed("1 atop 2").bars, []);
        assert_eq!(placed("sqrt {2}").bars.len(), 1);
        assert_eq!(placed("root 3 of 2").runs.len(), 3);
        // Limits are centered, other scripts follow.
        let sum = placed("sum _{1} ^{2}");
        assert_eq!((sum.runs[1].x, sum.runs[2].x), (212, 212));
        assert_eq!(placed("int _{1}").runs[1].x, 750);
        let matrix = placed("pmatrix{a & b # c & d}");
        assert_eq!(matrix.runs.len(), 6);
        assert_eq!(matrix.runs[1].x, matrix.runs[3].x);
        assert_eq!(placed("left ( a right )").runs.len(), 3);
        assert_eq!(symbol("alpha"), Some('α'));
        assert_eq!(symbol("Omega"), Some('Ω'));
    }

    #[test]
    fn damaged_scripts_end() {
        for script in [
            "",
            "}",
            "over",
            "^",
            "_ ^ _",
            "left",
            "left (",
            "right )",
            "root of",
            "sqrt",
            "a } b",
            "matrix{",
            "\"a",
            "# & #",
            "over over",
            "bar",
        ] {
            placed(script);
        }
        for part in ["{", "sqrt ", "left ( ", "a^", "matrix{", "1 over ", "bar "] {
            placed(&part.repeat(10_000));
        }
    }

    #[test]
    fn equations_fit_their_room() {
        let equation = Equation {
            script: "a over b".into(),
            size: 1000,
            color: 0xFF,
            baseline: 60,
        };
        let mut fonts = Fonts::new(fontdb::Database::new());
        let items = items(&equation, (3000, 1000), &mut fonts);
        let Some(Item::Line { line, .. }) = items.last() else {
            panic!("no text");
        };
        assert!(line.runs.iter().all(|r| r.size < 1000 && r.color == 0xFF));
        let Item::Rule { x, y, width, .. } = items[0] else {
            panic!("no bar");
        };
        assert!((0..1000).contains(&y));
        assert!((x * 2 + width - 3000).abs() < 10);
    }
}
