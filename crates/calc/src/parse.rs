//! Formulas as Excel writes them in files: English names, commas, `A1` references.

use std::sync::Arc;

use model::grid::{Area, At, CellError, Formula, MAX_COLUMNS, MAX_ROWS};

/// Deeper formulas could overflow the stack.
const MAX_DEPTH: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Power,
    Join,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Number(f64),
    Text(Arc<str>),
    Bool(bool),
    Error(CellError),
    /// An argument that was left out, as in `IF(A1,,2)`.
    Missing,
    Area(Area),
    Negate(Box<Expr>),
    /// `+A1`, which changes nothing but is not a reference any more.
    Plus(Box<Expr>),
    Percent(Box<Expr>),
    Binary(Operator, Box<Expr>, Box<Expr>),
    /// The name is in upper case.
    Call(String, Vec<Expr>),
}

/// The formula is wrong or uses something that is not supported yet, such as names, tables,
/// arrays and other files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("cannot read the formula at byte {0}")]
pub struct ParseError(pub usize);

/// References without a sheet name are to the sheet `home`.
pub fn parse(formula: &Formula, home: usize, sheets: &[String]) -> Result<Expr, ParseError> {
    let mut parser = Parser {
        text: &formula.text,
        pos: 0,
        offset: formula.offset,
        home,
        sheets,
        nesting: 0,
    };
    let (expr, _) = parser.expression(0)?;
    if parser.pos < parser.text.len() {
        return parser.fail();
    }
    Ok(expr)
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    offset: (i32, i32),
    home: usize,
    sheets: &'a [String],
    nesting: usize,
}

/// An expression and how deep it is.
type Parsed = Result<(Expr, usize), ParseError>;

enum Part {
    Cell(Option<At>),
    Column(Option<u32>),
    Row(Option<u32>),
}

impl<'a> Parser<'a> {
    fn fail<T>(&self) -> Result<T, ParseError> {
        Err(ParseError(self.pos))
    }

    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }

    fn skip_spaces(&mut self) {
        let rest = self.rest();
        self.pos += rest.len() - rest.trim_start_matches([' ', '\t', '\r', '\n']).len();
    }

    fn eat(&mut self, token: &str) -> bool {
        let found = self.rest().starts_with(token);
        if found {
            self.pos += token.len();
        }
        found
    }

    fn operator(&self) -> Option<(Operator, u8, usize)> {
        use Operator::*;
        // Longer ones first.
        let all = [
            ("<=", LessOrEqual, 1),
            (">=", GreaterOrEqual, 1),
            ("<>", NotEqual, 1),
            ("<", Less, 1),
            (">", Greater, 1),
            ("=", Equal, 1),
            ("&", Join, 2),
            ("+", Add, 3),
            ("-", Subtract, 3),
            ("*", Multiply, 4),
            ("/", Divide, 4),
            ("^", Power, 5),
        ];
        let found = all.iter().find(|(s, ..)| self.rest().starts_with(s));
        found.map(|(s, operator, level)| (*operator, *level, s.len()))
    }

    fn deeper(&self, depth: usize) -> Result<usize, ParseError> {
        if depth < MAX_DEPTH {
            Ok(depth + 1)
        } else {
            self.fail()
        }
    }

    /// Reads operators that bind tighter than `level`. All of them group from the left.
    fn expression(&mut self, level: u8) -> Parsed {
        self.nesting = self.deeper(self.nesting)?;
        let (mut left, mut depth) = self.operand()?;
        while let Some((operator, l, length)) = self.operator().filter(|(_, l, _)| *l > level) {
            self.pos += length;
            let (right, d) = self.expression(l)?;
            depth = self.deeper(depth.max(d))?;
            left = Expr::Binary(operator, Box::new(left), Box::new(right));
        }
        self.nesting -= 1;
        Ok((left, depth))
    }

    /// Signs bind tighter than any operator, so `-2^2` is 4.
    fn operand(&mut self) -> Parsed {
        self.skip_spaces();
        let sign = self.rest().chars().next().filter(|c| "+-".contains(*c));
        if let Some(sign) = sign {
            self.pos += 1;
            self.nesting = self.deeper(self.nesting)?;
            let (expr, depth) = self.operand()?;
            self.nesting -= 1;
            let expr = Box::new(expr);
            let signed = if sign == '-' {
                Expr::Negate(expr)
            } else {
                Expr::Plus(expr)
            };
            return Ok((signed, self.deeper(depth)?));
        }
        let (mut expr, mut depth) = self.primary()?;
        self.skip_spaces();
        while self.eat("%") {
            depth = self.deeper(depth)?;
            expr = Expr::Percent(Box::new(expr));
            self.skip_spaces();
        }
        Ok((expr, depth))
    }

    fn primary(&mut self) -> Parsed {
        let rest = self.rest();
        let Some(first) = rest.chars().next() else {
            return self.fail();
        };
        let expr = match first {
            '(' => {
                self.pos += 1;
                let inner = self.expression(0)?;
                if !self.eat(")") {
                    return self.fail();
                }
                return Ok(inner);
            }
            '"' => Expr::Text(self.quoted('"')?.into()),
            '#' => {
                let Some((error, name)) = CellError::starting(rest) else {
                    return self.fail();
                };
                self.pos += name.len();
                Expr::Error(error)
            }
            '\'' => {
                let sheet = self.quoted('\'')?;
                if !self.eat("!") {
                    return self.fail();
                }
                self.on_sheet(&sheet)?
            }
            '0'..='9' | '.' => {
                let digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
                if digits.starts_with(':') {
                    self.reference(self.home)?
                } else {
                    self.number()?
                }
            }
            _ => {
                let start = self.pos;
                let word = self.word();
                if word.is_empty() {
                    return self.fail();
                }
                if self.eat("(") {
                    return self.call(word);
                }
                if self.eat("!") {
                    self.on_sheet(word)?
                } else if word.eq_ignore_ascii_case("true") {
                    Expr::Bool(true)
                } else if word.eq_ignore_ascii_case("false") {
                    Expr::Bool(false)
                } else {
                    self.pos = start;
                    self.reference(self.home)?
                }
            }
        };
        Ok((expr, 1))
    }

    fn call(&mut self, name: &str) -> Parsed {
        let name = name.to_ascii_uppercase();
        // Marks functions that are newer than the file format.
        let name = name.trim_start_matches("_XLFN.").to_owned();
        let (mut args, mut depth) = (Vec::new(), 0);
        self.skip_spaces();
        if self.eat(")") {
            let expr = match name.as_str() {
                "TRUE" => Expr::Bool(true),
                "FALSE" => Expr::Bool(false),
                _ => Expr::Call(name, args),
            };
            return Ok((expr, 1));
        }
        loop {
            self.skip_spaces();
            if self.rest().starts_with([',', ')']) {
                args.push(Expr::Missing);
            } else {
                let (arg, d) = self.expression(0)?;
                depth = depth.max(d);
                args.push(arg);
            }
            if self.eat(")") {
                return Ok((Expr::Call(name, args), self.deeper(depth)?));
            }
            if !self.eat(",") {
                return self.fail();
            }
        }
    }

    /// Reads quoted text, in which a doubled quote stands for one.
    fn quoted(&mut self, quote: char) -> Result<String, ParseError> {
        let mut out = String::new();
        self.pos += 1;
        loop {
            let Some(end) = self.rest().find(quote) else {
                return self.fail();
            };
            out += &self.rest()[..end];
            self.pos += end + 1;
            if !self.rest().starts_with(quote) {
                return Ok(out);
            }
            out.push(quote);
            self.pos += 1;
        }
    }

    fn number(&mut self) -> Result<Expr, ParseError> {
        let bytes = self.rest().as_bytes();
        let digits = |mut i: usize| {
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            i
        };
        let mut end = digits(0);
        if bytes.get(end) == Some(&b'.') {
            end = digits(end + 1);
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let signed = matches!(bytes.get(end + 1), Some(b'+' | b'-'));
            let start = end + 1 + usize::from(signed);
            if digits(start) > start {
                end = digits(start);
            }
        }
        match self.rest()[..end].parse() {
            Ok(n) if f64::is_finite(n) => {
                self.pos += end;
                Ok(Expr::Number(n))
            }
            _ => self.fail(),
        }
    }

    fn word(&mut self) -> &'a str {
        let rest = self.rest();
        let is_part = |c: char| c.is_alphanumeric() || "_.$\\".contains(c);
        let word = &rest[..rest.find(|c| !is_part(c)).unwrap_or(rest.len())];
        self.pos += word.len();
        word
    }

    fn on_sheet(&mut self, name: &str) -> Result<Expr, ParseError> {
        let name = name.to_lowercase();
        let sheet = self.sheets.iter().position(|s| s.to_lowercase() == name);
        match sheet {
            Some(sheet) => self.reference(sheet),
            None => self.fail(),
        }
    }

    fn reference(&mut self, sheet: usize) -> Result<Expr, ParseError> {
        if let Some((error, name)) = CellError::starting(self.rest()) {
            self.pos += name.len();
            return Ok(Expr::Error(error));
        }
        let Some(first) = self.part() else {
            return self.fail();
        };
        let last = if self.eat(":") {
            let Some(last) = self.part() else {
                return self.fail();
            };
            Some(last)
        } else {
            None
        };
        // Corners may be given in any order. `None` is a place outside of the sheet.
        let corners = match (first, last) {
            (Part::Cell(a), None) => a.zip(a),
            (Part::Cell(a), Some(Part::Cell(b))) => a.zip(b),
            (Part::Column(a), Some(Part::Column(b))) => a.zip(b).map(|(a, b)| {
                let row = MAX_ROWS - 1;
                (At { row: 0, column: a }, At { row, column: b })
            }),
            (Part::Row(a), Some(Part::Row(b))) => a.zip(b).map(|(a, b)| {
                let column = MAX_COLUMNS - 1;
                (At { row: a, column: 0 }, At { row: b, column })
            }),
            _ => return self.fail(),
        };
        let Some((a, b)) = corners else {
            return Ok(Expr::Error(CellError::Reference));
        };
        Ok(Expr::Area(Area {
            sheet,
            first: At {
                row: a.row.min(b.row),
                column: a.column.min(b.column),
            },
            last: At {
                row: a.row.max(b.row),
                column: a.column.max(b.column),
            },
        }))
    }

    /// Reads `$A$1`, `$A` or `$1`.
    fn part(&mut self) -> Option<Part> {
        let word = self.word();
        let letters = word.strip_prefix('$').unwrap_or(word);
        let end = letters.find(|c: char| !c.is_ascii_alphabetic());
        let (letters, rest) = letters.split_at(end.unwrap_or(letters.len()));
        let row = |digits: &str, fixed: bool| -> Option<Option<u32>> {
            let is_number = digits.bytes().all(|b| b.is_ascii_digit());
            let row: u32 = digits.parse().ok().filter(|_| is_number)?;
            let row = row.checked_sub(1).filter(|r| *r < MAX_ROWS)?;
            Some(moved(row, self.offset.0, fixed, MAX_ROWS))
        };
        if letters.is_empty() {
            return Some(Part::Row(row(rest, word.starts_with('$'))?));
        }
        if letters.len() > 3 {
            return None;
        }
        let digit = |b: u8| u32::from(b.to_ascii_uppercase() - b'A' + 1);
        let column = letters.bytes().fold(0, |n, b| n * 26 + digit(b)) - 1;
        if column >= MAX_COLUMNS {
            return None;
        }
        let column = moved(column, self.offset.1, word.starts_with('$'), MAX_COLUMNS);
        if rest.is_empty() {
            return Some(Part::Column(column));
        }
        let digits = rest.strip_prefix('$').unwrap_or(rest);
        let row = row(digits, rest.starts_with('$'))?;
        let at = row.zip(column).map(|(row, column)| At { row, column });
        Some(Part::Cell(at))
    }
}

fn moved(i: u32, by: i32, fixed: bool, end: u32) -> Option<u32> {
    if fixed {
        return Some(i);
    }
    i.checked_add_signed(by).filter(|i| *i < end)
}
