//! Spreadsheets: sparse cells in blocks of rows, stored column by column.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::{Align, CharFormat};

pub const MAX_ROWS: u32 = 1_048_576;
pub const MAX_COLUMNS: u32 = 16_384;
/// Rows per block.
const BLOCK: u32 = 1024;

/// Position of a cell, counted from 0.
// shortcut: rows and columns have no ids of their own, add them with inserting and deleting rows
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct At {
    pub row: u32,
    pub column: u32,
}

impl fmt::Display for At {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}{}", column_name(self.column), self.row + 1)
    }
}

/// `A` for 0, `AA` for 26.
pub fn column_name(mut column: u32) -> String {
    let mut name = Vec::new();
    loop {
        name.insert(0, char::from(b'A' + (column % 26) as u8));
        if column < 26 {
            return name.into_iter().collect();
        }
        column = column / 26 - 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Place {
    pub sheet: usize,
    pub at: At,
}

/// Cells from `first` to `last`, both included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Area {
    pub sheet: usize,
    pub first: At,
    pub last: At,
}

impl Area {
    pub fn rows(&self) -> u32 {
        self.last.row - self.first.row + 1
    }

    pub fn columns(&self) -> u32 {
        self.last.column - self.first.column + 1
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.sheet == other.sheet
            && self.first.row <= other.last.row
            && other.first.row <= self.last.row
            && self.first.column <= other.last.column
            && other.first.column <= self.last.column
    }

    pub fn contains(&self, place: Place) -> bool {
        self.sheet == place.sheet
            && (self.first.row..=self.last.row).contains(&place.at.row)
            && (self.first.column..=self.last.column).contains(&place.at.column)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellError {
    Null,
    DivideByZero,
    Value,
    Reference,
    Name,
    Number,
    NotAvailable,
    Spill,
    Calculation,
}

impl CellError {
    const ALL: [(Self, &str); 9] = [
        (Self::Null, "#NULL!"),
        (Self::DivideByZero, "#DIV/0!"),
        (Self::Value, "#VALUE!"),
        (Self::Reference, "#REF!"),
        (Self::Name, "#NAME?"),
        (Self::Number, "#NUM!"),
        (Self::NotAvailable, "#N/A"),
        (Self::Spill, "#SPILL!"),
        (Self::Calculation, "#CALC!"),
    ];

    /// The error that `text` starts with.
    pub fn starting(text: &str) -> Option<(Self, &'static str)> {
        let is_start = |name: &str| {
            let start = text.get(..name.len());
            start.is_some_and(|start| start.eq_ignore_ascii_case(name))
        };
        Self::ALL.into_iter().find(|(_, name)| is_start(name))
    }
}

impl fmt::Display for CellError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (_, name) = Self::ALL[*self as usize];
        f.write_str(name)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Value {
    #[default]
    Empty,
    /// Dates too, as days since the start of the workbook's calendar.
    Number(f64),
    Text(Arc<str>),
    Bool(bool),
    Error(CellError),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Cell {
    /// For a formula, its last result.
    pub value: Value,
    pub style: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Formula {
    /// Without the leading `=`.
    pub text: Arc<str>,
    /// Rows and columns by which relative references move, for cells that share one formula.
    pub offset: (i32, i32),
}

impl Formula {
    /// The text as it reads in its own cell, with relative references moved.
    pub fn written(&self) -> Cow<'_, str> {
        if self.offset == (0, 0) {
            return Cow::Borrowed(&self.text);
        }
        let is_part = |c: char| c.is_alphanumeric() || "_.$\\".contains(c);
        let word_end = |text: &str| text.find(|c| !is_part(c)).unwrap_or(text.len());
        let mut out = String::with_capacity(self.text.len() + 8);
        let mut rest = &*self.text;
        while let Some(c) = rest.chars().next() {
            let length = match c {
                // A doubled quote reads as the start of another quoted part.
                '"' | '\'' => rest[1..].find(c).map_or(rest.len(), |i| i + 2),
                '[' => bracketed(rest),
                _ if is_part(c) => word_end(rest),
                _ => c.len_utf8(),
            };
            let (token, after) = rest.split_at(length);
            rest = after;
            // Functions, sheets and tables may be named like a cell.
            let is_name = after.starts_with(['(', '!', '['])
                || after
                    .strip_prefix(':')
                    .is_some_and(|last| last[word_end(last)..].starts_with('!'));
            let in_range = after.starts_with(':') || out.ends_with(':');
            match moved_reference(token, in_range, self.offset) {
                Some(moved) if is_part(c) && !is_name => out += &moved,
                _ => out += token,
            }
        }
        Cow::Owned(out)
    }
}

/// Length of the part in brackets that `text` starts with.
fn bracketed(text: &str) -> usize {
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return i + 1;
        }
    }
    text.len()
}

/// `word` moved by rows and columns, or `None` when it is not a reference. Whole rows and columns
/// such as `A` only count within a range.
fn moved_reference(word: &str, in_range: bool, by: (i32, i32)) -> Option<String> {
    let (is_first_fixed, rest) = match word.strip_prefix('$') {
        Some(rest) => (true, rest),
        None => (false, word),
    };
    let end = rest.find(|c: char| !c.is_ascii_alphabetic());
    let (letters, rest) = rest.split_at(end.unwrap_or(rest.len()));
    let (is_second_fixed, digits) = match rest.strip_prefix('$') {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let is_whole = letters.is_empty() || digits.is_empty();
    let is_reference = letters.len() <= 3
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !(is_whole && (is_second_fixed || !in_range))
        && !(letters.is_empty() && digits.is_empty());
    if !is_reference {
        return None;
    }
    let is_row_fixed = is_second_fixed || (letters.is_empty() && is_first_fixed);
    let outside = || Some("#REF!".into());
    let mut out = String::new();
    if !letters.is_empty() {
        let digit = |b: u8| u32::from(b.to_ascii_uppercase() - b'A' + 1);
        let column = letters.bytes().fold(0, |n, b| n * 26 + digit(b)) - 1;
        if column >= MAX_COLUMNS {
            return None;
        }
        let by = if is_first_fixed { 0 } else { by.1 };
        let column = column.checked_add_signed(by);
        let Some(column) = column.filter(|c| *c < MAX_COLUMNS) else {
            return outside();
        };
        out += if is_first_fixed { "$" } else { "" };
        out += &column_name(column);
    }
    if !digits.is_empty() {
        let row = digits.parse::<u32>().ok()?.checked_sub(1)?;
        if row >= MAX_ROWS {
            return None;
        }
        let row = row.checked_add_signed(if is_row_fixed { 0 } else { by.0 });
        let Some(row) = row.filter(|r| *r < MAX_ROWS) else {
            return outside();
        };
        out += if is_row_fixed { "$" } else { "" };
        out += &(row + 1).to_string();
    }
    Some(out)
}

/// Widths of columns or heights of rows in twips. Hidden ones are 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sizes {
    default: u32,
    /// Those that differ from the default, in order.
    spans: Vec<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    first: u32,
    last: u32,
    size: u32,
    /// Distance of `first` from the start of the sheet.
    start: u64,
}

impl Span {
    fn end(&self) -> u64 {
        self.start + u64::from(self.last - self.first + 1) * u64::from(self.size)
    }
}

impl Sizes {
    pub fn new(default: u32) -> Self {
        Self {
            default,
            spans: Vec::new(),
        }
    }

    /// Sets the size from `first` to `last`. Has to be called in order: a range that starts
    /// before the end of the one before is left out.
    pub fn push(&mut self, first: u32, last: u32, size: u32) {
        let is_next = self.spans.last().is_none_or(|s| s.last < first);
        if !is_next || last < first || size == self.default {
            return;
        }
        let start = self.start(first);
        match self.spans.last_mut() {
            Some(s) if s.last + 1 == first && s.size == size => s.last = last,
            _ => self.spans.push(Span {
                first,
                last,
                size,
                start,
            }),
        }
    }

    /// Distance of a row or column from the start of the sheet.
    pub fn start(&self, index: u32) -> u64 {
        let default = u64::from(self.default);
        let next = self.spans.partition_point(|s| s.first <= index);
        let Some(span) = next.checked_sub(1).map(|i| &self.spans[i]) else {
            return u64::from(index) * default;
        };
        if index <= span.last {
            span.start + u64::from(index - span.first) * u64::from(span.size)
        } else {
            span.end() + u64::from(index - span.last - 1) * default
        }
    }

    pub fn size(&self, index: u32) -> u32 {
        (self.start(index + 1) - self.start(index)) as u32
    }

    /// The row or column at a distance from the start. May be past the end of the sheet.
    pub fn at(&self, distance: u64) -> u32 {
        let next = self.spans.partition_point(|s| s.start <= distance);
        let (from, start) = match next.checked_sub(1).map(|i| &self.spans[i]) {
            Some(s) if distance < s.end() => {
                return s.first + ((distance - s.start) / u64::from(s.size)) as u32;
            }
            Some(s) => (s.last + 1, s.end()),
            None => (0, 0),
        };
        let more = (distance - start).checked_div(u64::from(self.default));
        let more = more.and_then(|n| u32::try_from(n).ok());
        from.saturating_add(more.unwrap_or(u32::MAX))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Vertical {
    Top,
    Middle,
    #[default]
    Bottom,
}

/// How a cell looks.
// shortcut: borders are not read, add them when cells are drawn with their own lines
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CellStyle {
    pub text: CharFormat,
    /// 0xRRGGBB
    pub fill: Option<u32>,
    /// Number format such as `#,##0`. Empty means `General`.
    pub number: Arc<str>,
    /// `None` puts numbers to the right and text to the left.
    pub align: Option<Align>,
    pub vertical: Vertical,
    pub wrap: bool,
}

/// Cells of one column with their row in the block.
type Block = Vec<(u16, Cell)>;

#[derive(Debug, Clone)]
pub struct Sheet {
    pub name: String,
    pub is_hidden: bool,
    pub has_gridlines: bool,
    pub columns: Sizes,
    pub rows: Sizes,
    /// Rows and columns that stay in place while scrolling.
    pub frozen: (u32, u32),
    /// First and last cell of areas shown as one cell.
    pub merged: Vec<(At, At)>,
    /// First and last cell of what a single formula fills.
    pub arrays: Vec<(At, At)>,
    /// First and last cell of areas whose content is also stored elsewhere: headers and totals of
    /// tables, and pivot tables.
    pub locked: Vec<(At, At)>,
    // shortcut: protects all cells, read which ones are unlocked when protected forms have to be filled in
    pub is_protected: bool,
    /// By column and block, so that whole columns are read in one go. Cells are sorted by row.
    blocks: BTreeMap<(u32, u32), Arc<Block>>,
    pub formulas: Arc<HashMap<At, Formula>>,
    size: (u32, u32),
}

impl Sheet {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            is_hidden: false,
            has_gridlines: true,
            // 64 and 20 pixels, as in a new workbook.
            columns: Sizes::new(960),
            rows: Sizes::new(300),
            frozen: (0, 0),
            merged: Vec::new(),
            arrays: Vec::new(),
            locked: Vec::new(),
            is_protected: false,
            blocks: BTreeMap::new(),
            formulas: Arc::default(),
            size: (0, 0),
        }
    }

    /// Rows and columns up to the last cell that was ever set.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn cell(&self, at: At) -> Option<&Cell> {
        let block = self.blocks.get(&(at.column, at.row / BLOCK))?;
        let row = (at.row % BLOCK) as u16;
        let i = block.binary_search_by_key(&row, |(row, _)| *row).ok()?;
        Some(&block[i].1)
    }

    pub fn value(&self, at: At) -> Value {
        self.cell(at).map_or(Value::Empty, |c| c.value.clone())
    }

    /// `at` has to be within `MAX_ROWS` and `MAX_COLUMNS`.
    pub fn set(&mut self, at: At, cell: Cell) {
        assert!(at.row < MAX_ROWS && at.column < MAX_COLUMNS);
        let block = self.blocks.entry((at.column, at.row / BLOCK)).or_default();
        let block = Arc::make_mut(block);
        let row = (at.row % BLOCK) as u16;
        // Files list cells from top to bottom.
        if block.last().is_none_or(|(last, _)| *last < row) {
            block.push((row, cell));
        } else {
            match block.binary_search_by_key(&row, |(row, _)| *row) {
                Ok(i) => block[i].1 = cell,
                Err(i) => block.insert(i, (row, cell)),
            }
        }
        self.size.0 = self.size.0.max(at.row + 1);
        self.size.1 = self.size.1.max(at.column + 1);
    }

    pub fn is_locked(&self, at: At) -> bool {
        let mut areas = self.arrays.iter().chain(&self.locked);
        self.is_protected
            || areas.any(|(first, last)| {
                (first.row..=last.row).contains(&at.row)
                    && (first.column..=last.column).contains(&at.column)
            })
    }

    /// Cells whose content, style or formula is not the same in `old`, an earlier state of this
    /// sheet. Skips what both states share.
    pub fn changed_since(&self, old: &Self) -> BTreeSet<At> {
        let mut changed = BTreeSet::new();
        let empty = Arc::default();
        let keys: BTreeSet<_> = self.blocks.keys().chain(old.blocks.keys()).collect();
        for key in keys {
            let block = |sheet: &Self| sheet.blocks.get(key).unwrap_or(&empty).clone();
            let (new, old): (Arc<Block>, Arc<Block>) = (block(self), block(old));
            if Arc::ptr_eq(&new, &old) {
                continue;
            }
            let differing = |a: &Block, b: &Block| -> Vec<At> {
                let find = |row| b.binary_search_by_key(row, |(row, _)| *row).ok();
                a.iter()
                    .filter(|(row, cell)| find(row).is_none_or(|i| b[i].1 != *cell))
                    .map(|(row, _)| At {
                        row: key.1 * BLOCK + u32::from(*row),
                        column: key.0,
                    })
                    .collect()
            };
            changed.extend(differing(&new, &old));
            changed.extend(differing(&old, &new));
        }
        changed.extend(self.formulas_changed_since(old));
        changed
    }

    pub fn formulas_changed_since(&self, old: &Self) -> Vec<At> {
        if Arc::ptr_eq(&self.formulas, &old.formulas) {
            return Vec::new();
        }
        let new = self.formulas.iter();
        let new = new.filter(|(at, formula)| old.formulas.get(at) != Some(formula));
        let gone = old.formulas.keys();
        let gone = gone.filter(|at| !self.formulas.contains_key(at));
        new.map(|(at, _)| at).chain(gone).copied().collect()
    }

    /// The cells that exist between two corners, column by column and from top to bottom.
    pub fn cells(&self, first: At, last: At) -> impl Iterator<Item = (At, &Cell)> {
        let columns = first.column..(last.column + 1).min(self.size.1);
        columns.flat_map(move |column| {
            let blocks = (column, first.row / BLOCK)..=(column, last.row / BLOCK);
            self.blocks
                .range(blocks)
                .flat_map(move |((_, block), cells)| {
                    let top = block * BLOCK;
                    let start = cells.partition_point(|(row, _)| top + u32::from(*row) < first.row);
                    let end = cells.partition_point(|(row, _)| top + u32::from(*row) <= last.row);
                    cells[start..end].iter().map(move |(row, cell)| {
                        let row = top + u32::from(*row);
                        (At { row, column }, cell)
                    })
                })
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Workbook {
    pub sheets: Vec<Sheet>,
    /// By `Cell::style`.
    pub styles: Vec<CellStyle>,
    /// Days count from 1904 instead of 1900.
    pub from_1904: bool,
    /// Formulas whose saved result is out of date because they cannot be calculated here.
    pub outdated: BTreeSet<Place>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_are_found_across_blocks() {
        let mut sheet = Sheet::new("a");
        let at = |row, column| At { row, column };
        let cell = |n| Cell {
            value: Value::Number(n),
            style: 0,
        };
        for (row, column) in [(5000, 2), (3, 2), (1023, 2), (1024, 2), (0, 0), (3, 2)] {
            sheet.set(at(row, column), cell(f64::from(row)));
        }
        assert_eq!(sheet.size(), (5001, 3));
        assert_eq!(sheet.value(at(1024, 2)), Value::Number(1024.));
        assert_eq!(sheet.value(at(1025, 2)), Value::Empty);
        let rows =
            |first, last| -> Vec<u32> { sheet.cells(first, last).map(|(at, _)| at.row).collect() };
        assert_eq!(rows(at(4, 1), at(1024, 9)), [1023, 1024]);
        let all = rows(at(0, 0), at(MAX_ROWS - 1, MAX_COLUMNS - 1));
        assert_eq!(all, [0, 3, 1023, 1024, 5000]);
    }

    #[test]
    fn shared_formulas_are_written_for_their_own_cell() {
        let written = |text: &str, offset| {
            let text = text.into();
            Formula { text, offset }.written().into_owned()
        };
        for (text, expected) in [
            ("A1+$A1*A$1-$A$1", "B3+$A3*B$1-$A$1"),
            ("SUM(A:B,1:$2)", "SUM(B:C,3:$2)"),
            ("LOG10(A1)&\"A1\"\"A1\"", "LOG10(B3)&\"A1\"\"A1\""),
            ("'A1 b'!A1+A1!A1", "'A1 b'!B3+A1!B3"),
            ("SUM(Q1:Q4!A1)", "SUM(Q1:Q4!B3)"),
            ("T1[[A1]:[B1]]+1+1.5E3+#REF!", "T1[[A1]:[B1]]+1+1.5E3+#REF!"),
            ("TRUE+rate_1+XFE1", "TRUE+rate_1+XFE1"),
        ] {
            assert_eq!(written(text, (2, 1)), expected);
        }
        assert_eq!(written("A1+B2", (-1, 0)), "#REF!+B1");
    }

    #[test]
    fn changes_are_found_between_states() {
        let mut old = Sheet::new("a");
        let at = |row, column| At { row, column };
        let cell = |n| Cell {
            value: Value::Number(n),
            style: 0,
        };
        for row in [0, 1, 2000] {
            old.set(at(row, 0), cell(1.));
        }
        let formula = Formula {
            text: "A1".into(),
            offset: (0, 0),
        };
        Arc::make_mut(&mut old.formulas).insert(at(7, 7), formula);
        let mut new = old.clone();
        assert!(new.changed_since(&old).is_empty());
        new.set(at(0, 0), cell(1.));
        new.set(at(1, 0), cell(2.));
        new.set(at(5, 3), cell(3.));
        Arc::make_mut(&mut new.formulas).clear();
        let expected = BTreeSet::from([at(1, 0), at(5, 3), at(7, 7)]);
        assert_eq!(new.changed_since(&old), expected);
        assert_eq!(old.changed_since(&new), expected);
    }

    #[test]
    fn sizes_and_distances_match() {
        let mut sizes = Sizes::new(10);
        sizes.push(2, 3, 25);
        sizes.push(4, 4, 25);
        sizes.push(6, 7, 0);
        // Overlaps the one before.
        sizes.push(7, 9, 99);
        let starts: Vec<_> = (0..10).map(|i| sizes.start(i)).collect();
        assert_eq!(starts, [0, 10, 20, 45, 70, 95, 105, 105, 105, 115]);
        for i in (0..10).filter(|i| sizes.size(*i) > 0) {
            assert_eq!(sizes.at(sizes.start(i)), i);
            assert_eq!(sizes.at(sizes.start(i + 1) - 1), i);
        }
        // Only the listed rows are visible.
        let mut hidden = Sizes::new(0);
        hidden.push(5, 5, 10);
        assert_eq!((hidden.at(0), hidden.at(9)), (5, 5));
        assert_eq!(hidden.at(10), u32::MAX);
    }

    #[test]
    fn columns_are_named() {
        let names = [0, 25, 26, 701, 702, MAX_COLUMNS - 1].map(column_name);
        assert_eq!(names, ["A", "Z", "AA", "ZZ", "AAA", "XFD"]);
    }
}
