//! Editing a workbook: reads what was typed, calculates what depends on it, and undoes it.

use std::sync::Arc;

use model::grid::{Cell, CellError, Formula, MAX_COLUMNS, MAX_ROWS, Place, Value, Workbook};
use serde::{Deserialize, Serialize};

use crate::{
    Expr, FUNCTIONS, Graph, evaluate,
    evaluate::{date, digits_15, plain_number},
    format::{is_date, is_percent},
    parse,
};

/// Limits of Excel, which refuses files that go past them.
const MAX_TEXT: usize = 32_767;
const MAX_FORMULA: usize = 8_192;
const MAX_FORMULA_TEXT: usize = 255;
const MAX_CALLS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("This cell cannot be changed here. It is protected or part of a table or an array.")]
    Locked,
    #[error("This formula cannot be read. Check its brackets, names and commas.")]
    Formula,
    #[error("{0} is not available yet, or has a wrong number of arguments.")]
    Function(String),
    #[error("This formula would depend on its own result.")]
    Circular,
    #[error("This is too long for a cell.")]
    TooLong,
    #[error("This cell does not exist.")]
    Missing,
}

/// A change by the user. The same steps on the same workbook always lead to the same state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    Enter(Vec<(Place, String)>),
    Undo,
    Redo,
}

/// A workbook with the states to go back to. States share the cells that are the same.
pub struct Editor {
    book: Arc<Workbook>,
    /// Built with the first edit. `None` after the formulas have changed.
    graph: Option<Graph>,
    undo: Vec<Arc<Workbook>>,
    redo: Vec<Arc<Workbook>>,
}

impl Editor {
    pub fn new(book: Arc<Workbook>) -> Self {
        Self {
            book,
            graph: None,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn book(&self) -> &Arc<Workbook> {
        &self.book
    }

    /// Returns whether anything has changed.
    pub fn run(&mut self, step: &Step) -> Result<bool, InputError> {
        let before = self.book.clone();
        match step {
            Step::Enter(edits) => self.enter(edits)?,
            Step::Undo => {
                self.undo();
            }
            Step::Redo => {
                self.redo();
            }
        }
        Ok(!Arc::ptr_eq(&before, &self.book))
    }

    /// Puts typed text into cells as one step. Changes all of them or none.
    pub fn enter(&mut self, edits: &[(Place, String)]) -> Result<(), InputError> {
        let mut book = Workbook::clone(&self.book);
        let mut changed = Vec::new();
        let mut has_new_formulas = false;
        for (place, text) in edits {
            let is_on_sheet = place.at.row < MAX_ROWS && place.at.column < MAX_COLUMNS;
            if !is_on_sheet || place.sheet >= book.sheets.len() {
                return Err(InputError::Missing);
            }
            if *text == editable(&book, *place) {
                continue;
            }
            if book.sheets[place.sheet].is_locked(place.at) {
                return Err(InputError::Locked);
            }
            has_new_formulas |= put(&mut book, *place, text)?;
            changed.push(*place);
        }
        if changed.is_empty() {
            return Ok(());
        }
        if has_new_formulas {
            self.graph = None;
        }
        let graph = self.graph.take().unwrap_or_else(|| Graph::new(&book));
        if has_new_formulas && changed.iter().any(|place| graph.is_circular(*place)) {
            // The graph belongs to the refused state.
            return Err(InputError::Circular);
        }
        graph.recalculate(&mut book, &changed);
        self.graph = Some(graph);
        self.undo
            .push(std::mem::replace(&mut self.book, book.into()));
        self.redo.clear();
        Ok(())
    }

    /// Returns whether there was anything to undo.
    pub fn undo(&mut self) -> bool {
        let state = self.undo.pop();
        let left = state.map(|state| self.go_to(state));
        self.redo.extend(left.clone());
        left.is_some()
    }

    pub fn redo(&mut self) -> bool {
        let state = self.redo.pop();
        let left = state.map(|state| self.go_to(state));
        self.undo.extend(left.clone());
        left.is_some()
    }

    fn go_to(&mut self, state: Arc<Workbook>) -> Arc<Workbook> {
        let mut sheets = state.sheets.iter().zip(&self.book.sheets);
        if sheets.any(|(a, b)| !Arc::ptr_eq(&a.formulas, &b.formulas)) {
            self.graph = None;
        }
        std::mem::replace(&mut self.book, state)
    }
}

/// Returns whether the formulas of the workbook have changed.
fn put(book: &mut Workbook, place: Place, text: &str) -> Result<bool, InputError> {
    if text.encode_utf16().count() > MAX_TEXT {
        return Err(InputError::TooLong);
    }
    let formula = if is_formula(text, format(book, place)) {
        Some(formula(book, place, &text[1..])?)
    } else {
        None
    };
    // The result of a new formula is calculated later.
    let value = match formula {
        Some(_) => Value::Empty,
        None => typed(book, place, text),
    };
    book.outdated.remove(&place);
    let sheet = &mut book.sheets[place.sheet];
    let style = sheet.cell(place.at).map_or(0, |c| c.style);
    sheet.set(place.at, Cell { value, style });
    if formula.is_none() && !sheet.formulas.contains_key(&place.at) {
        return Ok(false);
    }
    let formulas = Arc::make_mut(&mut sheet.formulas);
    match formula {
        Some(formula) => formulas.insert(place.at, formula),
        None => formulas.remove(&place.at),
    };
    Ok(true)
}

fn format(book: &Workbook, place: Place) -> &str {
    let cell = book.sheets[place.sheet].cell(place.at);
    let style = cell.and_then(|c| book.styles.get(c.style as usize));
    style.map_or("", |s| &s.number)
}

fn is_formula(text: &str, format: &str) -> bool {
    text.len() > 1 && text.starts_with('=') && format != "@"
}

fn formula(book: &Workbook, place: Place, text: &str) -> Result<Formula, InputError> {
    if text.encode_utf16().count() > MAX_FORMULA {
        return Err(InputError::TooLong);
    }
    // Files have names of functions and columns in upper case.
    let mut quote = None;
    let upper = text.chars().map(|c| match quote {
        Some(q) => {
            quote = quote.filter(|_| c != q);
            c
        }
        None => {
            quote = Some(c).filter(|c| matches!(c, '"' | '\''));
            c.to_ascii_uppercase()
        }
    });
    let formula = Formula {
        text: upper.collect::<String>().trim().into(),
        offset: (0, 0),
    };
    let names: Vec<_> = book.sheets.iter().map(|s| s.name.clone()).collect();
    let expr = parse(&formula, place.sheet, &names).map_err(|_| InputError::Formula)?;
    check(&expr, 0)?;
    Ok(formula)
}

/// Excel does not open files with formulas that it would not accept itself.
fn check(expr: &Expr, calls: usize) -> Result<(), InputError> {
    match expr {
        Expr::Text(text) if text.encode_utf16().count() > MAX_FORMULA_TEXT => {
            Err(InputError::TooLong)
        }
        Expr::Negate(inner) | Expr::Plus(inner) | Expr::Percent(inner) => check(inner, calls),
        Expr::Binary(_, a, b) => check(a, calls).and_then(|()| check(b, calls)),
        Expr::Call(name, args) => {
            let known = FUNCTIONS.iter().find(|(known, ..)| known == name);
            if !known.is_some_and(|(_, least, most)| (*least..=*most).contains(&args.len())) {
                return Err(InputError::Function(name.clone()));
            }
            if calls == MAX_CALLS {
                return Err(InputError::Formula);
            }
            args.iter().try_for_each(|arg| check(arg, calls + 1))
        }
        _ => Ok(()),
    }
}

/// What typed text means in a cell. The number format of the cell stays, so dates and percentages
/// are only read where they are shown as such.
// shortcut: `12%` or a date in a cell without such a format stays text, set the format when styles can be changed
fn typed(book: &Workbook, place: Place, text: &str) -> Value {
    let format = format(book, place);
    let as_text = |text: &str| Value::Text(text.into());
    if text.is_empty() {
        return Value::Empty;
    }
    if format == "@" {
        return as_text(text);
    }
    if let Some(rest) = text.strip_prefix('\'') {
        return as_text(rest);
    }
    let trimmed = text.trim();
    if is_percent(format) {
        let percentage = trimmed.strip_suffix('%');
        if let Some(n) = number(percentage.unwrap_or(trimmed)) {
            // As in Excel, 10 and 0.1 are both 10%.
            let is_share = percentage.is_none() && n.abs() < 1.;
            return Value::Number(if is_share { n } else { n / 100. });
        }
    }
    if is_date(format)
        && let Some(n) = day(book, trimmed)
    {
        return Value::Number(n);
    }
    if let Some(n) = number(trimmed) {
        return Value::Number(n);
    }
    match CellError::starting(trimmed) {
        Some((error, name)) if name.len() == trimmed.len() => Value::Error(error),
        _ if trimmed.eq_ignore_ascii_case("true") => Value::Bool(true),
        _ if trimmed.eq_ignore_ascii_case("false") => Value::Bool(false),
        _ => as_text(text),
    }
}

/// Reads `-1234.5`, `1E5` and `1,234.5`.
fn number(text: &str) -> Option<f64> {
    if !text.contains(',') {
        return plain_number(text);
    }
    let whole = text.trim_start_matches(['+', '-']);
    let whole = whole.split_once('.').map_or(whole, |(whole, _)| whole);
    let mut groups = whole.split(',');
    let is_digits = |g: &str| g.bytes().all(|b| b.is_ascii_digit());
    let first = groups.next()?;
    let is_grouped = (1..=3).contains(&first.len())
        && is_digits(first)
        && groups.all(|g| g.len() == 3 && is_digits(g));
    is_grouped.then(|| plain_number(&text.replace(',', "")))?
}

/// Reads `2025-02-01` and `2025/2/1`.
fn day(book: &Workbook, text: &str) -> Option<f64> {
    let parts: Vec<&str> = text.split(['-', '/']).collect();
    let [year, month, day] = parts[..] else {
        return None;
    };
    let part = |s: &str| s.parse::<u16>().ok().map(i64::from);
    let wanted = (part(year)?, part(month)?, part(day)?);
    let args = [wanted.0, wanted.1, wanted.2].map(|n| Expr::Number(n as f64));
    let Some(Value::Number(n)) = evaluate(book, &Expr::Call("DATE".into(), args.into())) else {
        return None;
    };
    // `DATE` turns February 30 into a day in March.
    (date(n, book.from_1904) == Some(wanted)).then_some(n)
}

/// The content of a cell as text to edit. Entering it again changes nothing.
pub fn editable(book: &Workbook, place: Place) -> String {
    let sheet = &book.sheets[place.sheet];
    if let Some(formula) = sheet.formulas.get(&place.at) {
        return format!("={}", formula.written());
    }
    let value = sheet.value(place.at);
    let format = format(book, place);
    match &value {
        Value::Empty => String::new(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Error(error) => error.to_string(),
        Value::Text(text) => {
            let is_same = typed(book, place, text) == value && !is_formula(text, format);
            if is_same || format == "@" {
                text.to_string()
            } else {
                format!("'{text}")
            }
        }
        Value::Number(n) => {
            let special = if is_percent(format) {
                Some(format!("{}%", digits_15(n * 100.)))
            } else if is_date(format) {
                date(*n, book.from_1904).map(|(y, m, d)| format!("{y}-{m:02}-{d:02}"))
            } else {
                None
            };
            // A time of day, for example, is not in the text of a date.
            special
                .filter(|text| typed(book, place, text) == value)
                .unwrap_or_else(|| {
                    let n = digits_15(*n);
                    if n == 0. || (1e-5..1e15).contains(&n.abs()) {
                        n.to_string()
                    } else {
                        format!("{n:E}")
                    }
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::grid::{At, CellStyle, Sheet};

    fn place(row: u32, column: u32) -> Place {
        let at = At { row, column };
        Place { sheet: 0, at }
    }

    /// Columns are for any value, percentages, dates and text.
    fn editor() -> Editor {
        let style = |number: &str| CellStyle {
            number: number.into(),
            ..CellStyle::default()
        };
        let mut sheet = Sheet::new("Data");
        for column in 0..4 {
            for row in 0..5 {
                let value = Value::Empty;
                let style = column;
                sheet.set(At { row, column }, Cell { value, style });
            }
        }
        let book = Workbook {
            sheets: vec![sheet],
            styles: ["", "0.0%", "yyyy-mm-dd", "@"].map(style).into(),
            ..Workbook::default()
        };
        Editor::new(book.into())
    }

    #[test]
    fn typed_text_is_read_and_can_be_edited_again() {
        let mut editor = editor();
        let text = |s: &str| Value::Text(s.into());
        for (column, typed, value, again) in [
            (0, "1,234.5", Value::Number(1234.5), "1234.5"),
            (0, "1,23", text("1,23"), "1,23"),
            (0, "-2e3", Value::Number(-2000.), "-2000"),
            (0, "1E+20", Value::Number(1e20), "1E20"),
            (0, "true", Value::Bool(true), "TRUE"),
            (0, "#n/a", Value::Error(CellError::NotAvailable), "#N/A"),
            (0, "'007", text("007"), "'007"),
            (0, "'=1", text("=1"), "'=1"),
            (0, "=", text("="), "="),
            (0, "2025-02-01", text("2025-02-01"), "2025-02-01"),
            (0, " 한글 ", text(" 한글 "), " 한글 "),
            (1, "12.5", Value::Number(0.125), "12.5%"),
            (1, "12%", Value::Number(0.12), "12%"),
            (1, "0.5", Value::Number(0.5), "50%"),
            (2, "2025/2/1", Value::Number(45689.), "2025-02-01"),
            (2, "2025-02-30", text("2025-02-30"), "2025-02-30"),
            (2, "45689.5", Value::Number(45689.5), "45689.5"),
            (3, "007", text("007"), "007"),
            (3, "=1", text("=1"), "=1"),
            (0, "", Value::Empty, ""),
        ] {
            let at = place(0, column);
            editor.enter(&[(at, typed.into())]).unwrap();
            assert_eq!(editor.book.sheets[0].value(at.at), value, "{typed}");
            assert_eq!(editable(&editor.book, at), again, "{typed}");
            let before = editor.book.clone();
            editor.enter(&[(at, again.into())]).unwrap();
            assert!(Arc::ptr_eq(&before, &editor.book), "{typed}");
        }
    }

    #[test]
    fn edits_are_calculated_and_undone() {
        let mut editor = editor();
        let (a1, a2, a3) = (place(0, 0), place(1, 0), place(2, 0));
        let value = |editor: &Editor, place: Place| editor.book.sheets[0].value(place.at);
        editor
            .enter(&[(a1, "2".into()), (a2, "=sum(a1,3)&\"a1\"".into())])
            .unwrap();
        assert_eq!(value(&editor, a2), Value::Text("5a1".into()));
        assert_eq!(editable(&editor.book, a2), "=SUM(A1,3)&\"a1\"");
        editor.enter(&[(a1, "4".into())]).unwrap();
        assert_eq!(value(&editor, a2), Value::Text("7a1".into()));
        editor.enter(&[(a2, "x".into())]).unwrap();
        assert!(editor.book.sheets[0].formulas.is_empty());

        assert!(editor.undo() && editor.undo());
        assert_eq!(value(&editor, a2), Value::Text("5a1".into()));
        assert!(editor.redo());
        assert_eq!(value(&editor, a2), Value::Text("7a1".into()));
        editor.enter(&[(a1, "5".into())]).unwrap();
        assert_eq!(value(&editor, a2), Value::Text("8a1".into()));
        assert!(!editor.redo());

        let before = editor.book.clone();
        for (at, text, error) in [
            (a1, "=A2", InputError::Circular),
            (a3, "=A3+1", InputError::Circular),
            (a3, "=1+", InputError::Formula),
            (a3, "=Total", InputError::Formula),
            (a3, "=now()", InputError::Function("NOW".into())),
            (a3, "=ABS(1,2)", InputError::Function("ABS".into())),
        ] {
            assert_eq!(editor.enter(&[(at, text.into())]), Err(error), "{text}");
        }
        assert!(Arc::ptr_eq(&before, &editor.book));
        // A refused formula leaves nothing behind.
        editor.enter(&[(a1, "6".into())]).unwrap();
        assert_eq!(value(&editor, a2), Value::Text("9a1".into()));
        assert!(editor.undo() && editor.undo() && editor.undo() && editor.undo());
        assert!(!editor.undo());
    }

    #[test]
    fn locked_cells_are_not_changed() {
        let mut book = Workbook::clone(&editor().book);
        let (first, last) = (At { row: 1, column: 0 }, At { row: 2, column: 1 });
        book.sheets[0].locked.push((first, last));
        let mut editor = Editor::new(book.into());
        let edits = [(place(0, 0), "1".into()), (place(2, 1), "1".into())];
        assert_eq!(editor.enter(&edits), Err(InputError::Locked));
        assert_eq!(editor.book.sheets[0].value(place(0, 0).at), Value::Empty);
        assert!(editor.enter(&edits[..1]).is_ok());
        let mut elsewhere = place(0, 0);
        elsewhere.sheet = 1;
        for at in [elsewhere, place(MAX_ROWS, 0), place(0, MAX_COLUMNS)] {
            let step = Step::Enter(vec![(at, "1".into())]);
            assert_eq!(editor.run(&step), Err(InputError::Missing));
        }
    }
}
