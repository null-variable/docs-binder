//! Values of formulas. Where Excel's result is not certain, there is none, and the caller keeps
//! the last value from the file: an old value is safer than a wrong one.

use std::cmp::Ordering;

use model::grid::{Area, At, CellError, Value, Workbook};

use crate::parse::{Expr, Operator};

/// Why there is no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The cell shows this error.
    Error(CellError),
    /// The result is not known.
    Unsupported,
}

impl From<CellError> for Stop {
    fn from(error: CellError) -> Self {
        Self::Error(error)
    }
}

type Result<T> = std::result::Result<T, Stop>;

/// Names of the functions with their fewest and most arguments.
pub const FUNCTIONS: &[(&str, usize, usize)] = &[
    ("ABS", 1, 1),
    ("AND", 1, 255),
    ("AVERAGE", 1, 255),
    ("AVERAGEIF", 2, 3),
    ("CONCATENATE", 1, 255),
    ("COUNT", 1, 255),
    ("COUNTA", 1, 255),
    ("COUNTBLANK", 1, 1),
    ("COUNTIF", 2, 2),
    ("DATE", 3, 3),
    ("DAY", 1, 1),
    ("HLOOKUP", 3, 4),
    ("IF", 2, 3),
    ("IFERROR", 2, 2),
    ("IFNA", 2, 2),
    ("INDEX", 2, 3),
    ("INT", 1, 1),
    ("ISBLANK", 1, 1),
    ("ISERROR", 1, 1),
    ("ISNUMBER", 1, 1),
    ("ISTEXT", 1, 1),
    ("LEFT", 1, 2),
    ("LEN", 1, 1),
    ("LOWER", 1, 1),
    ("MATCH", 2, 3),
    ("MAX", 1, 255),
    ("MID", 3, 3),
    ("MIN", 1, 255),
    ("MOD", 2, 2),
    ("MONTH", 1, 1),
    ("NOT", 1, 1),
    ("OR", 1, 255),
    ("POWER", 2, 2),
    ("PRODUCT", 1, 255),
    ("RIGHT", 1, 2),
    ("ROUND", 2, 2),
    ("ROUNDDOWN", 2, 2),
    ("ROUNDUP", 2, 2),
    ("SQRT", 1, 1),
    ("SUM", 1, 255),
    ("SUMIF", 2, 3),
    ("TRIM", 1, 1),
    ("UPPER", 1, 1),
    ("VLOOKUP", 3, 4),
    ("YEAR", 1, 1),
];

enum Operand {
    Value(Value),
    Area(Area),
}

/// The value of a formula, or `None` when it is not known.
pub fn evaluate(book: &Workbook, expr: &Expr) -> Option<Value> {
    let evaluator = Evaluator { book };
    match evaluator.value(expr) {
        Ok(Value::Number(n)) if evaluator.is_rounding_error(expr, n) => Some(Value::Number(0.)),
        // A formula that refers to an empty cell shows 0.
        Ok(Value::Empty) => Some(Value::Number(0.)),
        Ok(value) => Some(value),
        Err(Stop::Error(error)) => Some(Value::Error(error)),
        Err(Stop::Unsupported) => None,
    }
}

struct Evaluator<'a> {
    book: &'a Workbook,
}

impl Evaluator<'_> {
    fn operand(&self, expr: &Expr) -> Result<Operand> {
        let value = match expr {
            Expr::Number(n) => Value::Number(*n),
            Expr::Text(text) => Value::Text(text.clone()),
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Error(error) => return Err((*error).into()),
            Expr::Missing => Value::Empty,
            Expr::Area(area) => return Ok(Operand::Area(*area)),
            Expr::Plus(inner) => self.value(inner)?,
            Expr::Negate(inner) => Value::Number(-self.number(inner)?),
            Expr::Percent(inner) => Value::Number(self.number(inner)? / 100.),
            Expr::Binary(operator, a, b) => self.binary(*operator, a, b)?,
            Expr::Call(name, args) => return self.call(name, args),
        };
        Ok(Operand::Value(value))
    }

    /// Excel shows 0 when the last step of a formula adds or subtracts and leaves next to nothing.
    // shortcut: `=(0.1+0.2-0.3)` is not 0 in Excel, keep parentheses in `Expr` when that matters
    fn is_rounding_error(&self, expr: &Expr, n: f64) -> bool {
        let Expr::Binary(Operator::Add | Operator::Subtract, a, _) = expr else {
            return false;
        };
        let limit = 2f64.powi(-48);
        n != 0. && self.number(a).is_ok_and(|a| n.abs() < a.abs() * limit)
    }

    fn value(&self, expr: &Expr) -> Result<Value> {
        let value = match self.operand(expr)? {
            Operand::Value(value) => value,
            Operand::Area(area) if area.first == area.last => self.at(area, area.first),
            // Several values at once need arrays.
            Operand::Area(_) => return Err(Stop::Unsupported),
        };
        match value {
            Value::Error(error) => Err(error.into()),
            value => Ok(value),
        }
    }

    fn at(&self, area: Area, at: At) -> Value {
        self.book.sheets[area.sheet].value(at)
    }

    fn cells(&self, area: Area) -> impl Iterator<Item = (At, &Value)> {
        let cells = self.book.sheets[area.sheet].cells(area.first, area.last);
        cells
            .map(|(at, cell)| (at, &cell.value))
            .filter(|(_, value)| **value != Value::Empty)
    }

    fn number(&self, expr: &Expr) -> Result<f64> {
        to_number(&self.value(expr)?)
    }

    fn text(&self, expr: &Expr) -> Result<String> {
        to_text(&self.value(expr)?)
    }

    fn truth(&self, expr: &Expr) -> Result<bool> {
        to_truth(&self.value(expr)?)
    }

    fn area(&self, expr: &Expr) -> Result<Area> {
        match self.operand(expr)? {
            Operand::Area(area) => Ok(area),
            Operand::Value(_) => Err(Stop::Unsupported),
        }
    }

    fn binary(&self, operator: Operator, a: &Expr, b: &Expr) -> Result<Value> {
        let (a, b) = (self.value(a)?, self.value(b)?);
        let numbers = || Ok::<_, Stop>((to_number(&a)?, to_number(&b)?));
        let compare = |is: fn(Ordering) -> bool| Value::Bool(is(compare(&a, &b)));
        Ok(match operator {
            Operator::Add => finite(numbers().map(|(a, b)| a + b)?)?,
            Operator::Subtract => finite(numbers().map(|(a, b)| a - b)?)?,
            Operator::Multiply => finite(numbers().map(|(a, b)| a * b)?)?,
            Operator::Divide => {
                let (a, b) = numbers()?;
                finite(a / non_zero(b)?)?
            }
            Operator::Power => {
                let (a, b) = numbers()?;
                power(a, b)?
            }
            Operator::Join => Value::Text((to_text(&a)? + &to_text(&b)?).into()),
            Operator::Equal => compare(Ordering::is_eq),
            Operator::NotEqual => compare(Ordering::is_ne),
            Operator::Less => compare(Ordering::is_lt),
            Operator::LessOrEqual => compare(Ordering::is_le),
            Operator::Greater => compare(Ordering::is_gt),
            Operator::GreaterOrEqual => compare(Ordering::is_ge),
        })
    }

    /// Numbers in the arguments. Text and truth values count only when they are given directly.
    fn numbers(&self, args: &[Expr]) -> Result<Vec<f64>> {
        let mut out = Vec::new();
        for arg in args {
            match self.operand(arg)? {
                Operand::Value(value) => out.push(to_number(&value)?),
                Operand::Area(area) => {
                    for (_, value) in self.cells(area) {
                        match value {
                            Value::Number(n) => out.push(*n),
                            Value::Error(error) => return Err((*error).into()),
                            _ => {}
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    fn truths(&self, args: &[Expr]) -> Result<Vec<bool>> {
        let mut out = Vec::new();
        for arg in args {
            match self.operand(arg)? {
                Operand::Value(value) => out.push(to_truth(&value)?),
                Operand::Area(area) => {
                    for (_, value) in self.cells(area) {
                        if !matches!(value, Value::Text(_)) {
                            out.push(to_truth(value)?);
                        }
                    }
                }
            }
        }
        if out.is_empty() {
            return Err(CellError::Value.into());
        }
        Ok(out)
    }

    fn call(&self, name: &str, args: &[Expr]) -> Result<Operand> {
        let known = FUNCTIONS.iter().find(|(known, ..)| *known == name);
        if !known.is_some_and(|(_, least, most)| (*least..=*most).contains(&args.len())) {
            return Err(Stop::Unsupported);
        }
        let text = |text: String| Value::Text(text.into());
        let count = |n: usize| Value::Number(n as f64);
        let value = match name {
            "IF" => {
                return match (self.truth(&args[0])?, args.get(2)) {
                    (true, _) => self.operand(&args[1]),
                    (false, Some(other)) => self.operand(other),
                    (false, None) => Ok(Operand::Value(Value::Bool(false))),
                };
            }
            "INDEX" => return self.index(args).map(Operand::Area),
            "IFERROR" => match self.value(&args[0]) {
                Err(Stop::Error(_)) => self.value(&args[1])?,
                other => other?,
            },
            "IFNA" => match self.value(&args[0]) {
                Err(Stop::Error(CellError::NotAvailable)) => self.value(&args[1])?,
                other => other?,
            },
            "ISERROR" => match self.value(&args[0]) {
                Err(Stop::Unsupported) => return Err(Stop::Unsupported),
                other => Value::Bool(other.is_err()),
            },
            "ISBLANK" | "ISNUMBER" | "ISTEXT" => {
                let value = match self.value(&args[0]) {
                    Err(Stop::Error(error)) => Value::Error(error),
                    other => other?,
                };
                Value::Bool(match name {
                    "ISBLANK" => value == Value::Empty,
                    "ISNUMBER" => matches!(value, Value::Number(_)),
                    _ => matches!(value, Value::Text(_)),
                })
            }
            "AND" => Value::Bool(self.truths(args)?.into_iter().all(|b| b)),
            "OR" => Value::Bool(self.truths(args)?.into_iter().any(|b| b)),
            "NOT" => Value::Bool(!self.truth(&args[0])?),
            "SUM" => finite(self.numbers(args)?.iter().sum())?,
            "PRODUCT" => {
                let numbers = self.numbers(args)?;
                let is_empty = numbers.is_empty();
                finite(if is_empty {
                    0.
                } else {
                    numbers.iter().product()
                })?
            }
            "AVERAGE" => average(&self.numbers(args)?)?,
            "MIN" => Value::Number(
                self.numbers(args)?
                    .into_iter()
                    .reduce(f64::min)
                    .unwrap_or(0.),
            ),
            "MAX" => Value::Number(
                self.numbers(args)?
                    .into_iter()
                    .reduce(f64::max)
                    .unwrap_or(0.),
            ),
            "COUNT" | "COUNTA" => {
                let is_counted = |v: &Value| name == "COUNTA" || matches!(v, Value::Number(_));
                let mut n = 0;
                for arg in args {
                    n += match self.operand(arg) {
                        Ok(Operand::Area(area)) => {
                            self.cells(area).filter(|(_, v)| is_counted(v)).count()
                        }
                        Ok(Operand::Value(_)) if name == "COUNTA" => 1,
                        Ok(Operand::Value(value)) => usize::from(to_number(&value).is_ok()),
                        Err(Stop::Error(_)) => usize::from(name == "COUNTA"),
                        Err(Stop::Unsupported) => return Err(Stop::Unsupported),
                    };
                }
                count(n)
            }
            "COUNTBLANK" => {
                let area = self.area(&args[0])?;
                let is_filled = |v: &Value| !matches!(v, Value::Text(t) if t.is_empty());
                let filled = self.cells(area).filter(|(_, v)| is_filled(v)).count();
                Value::Number(cell_count(area) - filled as f64)
            }
            "COUNTIF" => {
                let area = self.area(&args[0])?;
                let criterion = Criterion::new(&self.value(&args[1])?)?;
                let (mut filled, mut n) = (0, 0);
                for (_, value) in self.cells(area) {
                    filled += 1;
                    n += usize::from(criterion.matches(value));
                }
                let is_blank_counted = criterion.matches(&Value::Empty);
                let blank = cell_count(area) - f64::from(filled);
                Value::Number(n as f64 + if is_blank_counted { blank } else { 0. })
            }
            "SUMIF" | "AVERAGEIF" => {
                let numbers = self.numbers_if(args)?;
                if name == "SUMIF" {
                    finite(numbers.iter().sum())?
                } else {
                    average(&numbers)?
                }
            }
            "ABS" => Value::Number(self.number(&args[0])?.abs()),
            "INT" => Value::Number(self.number(&args[0])?.floor()),
            "SQRT" => finite(self.number(&args[0])?.sqrt())?,
            "POWER" => power(self.number(&args[0])?, self.number(&args[1])?)?,
            "MOD" => {
                let (a, b) = (self.number(&args[0])?, self.number(&args[1])?);
                finite(a - b * (a / non_zero(b)?).floor())?
            }
            "ROUND" | "ROUNDUP" | "ROUNDDOWN" => {
                let (n, digits) = (self.number(&args[0])?, self.number(&args[1])?);
                let round = match name {
                    "ROUND" => f64::round,
                    "ROUNDUP" => |n: f64| n.abs().ceil().copysign(n),
                    _ => f64::trunc,
                };
                finite(rounded(n, digits.trunc(), round))?
            }
            "VLOOKUP" | "HLOOKUP" => self.table_lookup(name == "VLOOKUP", args)?,
            "MATCH" => {
                let kind = args.get(2).map_or(Ok(1.), |arg| self.number(arg))?;
                let (needle, area) = (self.value(&args[0])?, self.area(&args[1])?);
                if area.rows() > 1 && area.columns() > 1 {
                    return Err(CellError::NotAvailable.into());
                }
                Value::Number(f64::from(self.find(&needle, area, kind)? + 1))
            }
            "LEN" => count(self.text(&args[0])?.encode_utf16().count()),
            "LEFT" | "RIGHT" | "MID" => {
                let units: Vec<u16> = self.text(&args[0])?.encode_utf16().collect();
                let length = args.last().filter(|_| args.len() > 1);
                let length = length.map_or(Ok(1.), |arg| self.number(arg))?;
                let start = match name {
                    "MID" => self.number(&args[1])?.trunc() - 1.,
                    _ => 0.,
                };
                if length < 0. || start < 0. {
                    return Err(CellError::Value.into());
                }
                let length = (length as usize).min(units.len());
                let start = match name {
                    "RIGHT" => units.len() - length,
                    _ => (start as usize).min(units.len()),
                };
                let end = (start + length).min(units.len());
                text(String::from_utf16_lossy(&units[start..end]))
            }
            "TRIM" => {
                let full = self.text(&args[0])?;
                let words: Vec<_> = full.split(' ').filter(|w| !w.is_empty()).collect();
                text(words.join(" "))
            }
            "UPPER" => text(self.text(&args[0])?.to_uppercase()),
            "LOWER" => text(self.text(&args[0])?.to_lowercase()),
            "CONCATENATE" => {
                let parts: Result<Vec<_>> = args.iter().map(|arg| self.text(arg)).collect();
                text(parts?.concat())
            }
            "DATE" => {
                let [year, month, day] = [0, 1, 2].map(|i| self.number(&args[i]));
                let (year, month, day) = (year?.trunc(), month?.trunc(), day?.trunc());
                Value::Number(self.serial(year, month, day)?)
            }
            "YEAR" | "MONTH" | "DAY" => {
                let (year, month, day) = self.date(self.number(&args[0])?)?;
                Value::Number(match name {
                    "YEAR" => year as f64,
                    "MONTH" => month as f64,
                    _ => day as f64,
                })
            }
            // In the table, but not here.
            _ => return Err(Stop::Unsupported),
        };
        Ok(Operand::Value(value))
    }

    fn index(&self, args: &[Expr]) -> Result<Area> {
        let area = self.area(&args[0])?;
        let mut row = self.number(&args[1])?.trunc();
        let mut column = 1.;
        if let Some(arg) = args.get(2) {
            column = self.number(arg)?.trunc();
        } else if area.rows() == 1 {
            (row, column) = (1., row);
        } else if area.columns() > 1 {
            return Err(CellError::Reference.into());
        }
        if row < 0. || column < 0. {
            return Err(CellError::Value.into());
        }
        if row > f64::from(area.rows()) || column > f64::from(area.columns()) {
            return Err(CellError::Reference.into());
        }
        if row == 0. || column == 0. {
            // A whole row or column.
            return Err(Stop::Unsupported);
        }
        let at = At {
            row: area.first.row + row as u32 - 1,
            column: area.first.column + column as u32 - 1,
        };
        Ok(Area {
            first: at,
            last: at,
            ..area
        })
    }

    /// Numbers of `SUMIF` and `AVERAGEIF` whose cell in the first area matches.
    fn numbers_if(&self, args: &[Expr]) -> Result<Vec<f64>> {
        let tested = self.area(&args[0])?;
        let criterion = Criterion::new(&self.value(&args[1])?)?;
        let summed = args.get(2).map_or(Ok(tested), |arg| self.area(arg))?;
        // Only the top left corner of the summed area counts.
        let last = At {
            row: summed.first.row + tested.rows() - 1,
            column: summed.first.column + tested.columns() - 1,
        };
        let mut out = Vec::new();
        for (at, value) in self.cells(Area { last, ..summed }) {
            let at = At {
                row: at.row - summed.first.row + tested.first.row,
                column: at.column - summed.first.column + tested.first.column,
            };
            if criterion.matches(&self.at(tested, at)) {
                match value {
                    Value::Number(n) => out.push(*n),
                    Value::Error(error) => return Err((*error).into()),
                    _ => {}
                }
            }
        }
        Ok(out)
    }

    fn table_lookup(&self, vertical: bool, args: &[Expr]) -> Result<Value> {
        let (needle, area) = (self.value(&args[0])?, self.area(&args[1])?);
        let line = self.number(&args[2])?.trunc();
        let sorted = args.get(3).map_or(Ok(true), |arg| self.truth(arg))?;
        let lines = if vertical {
            area.columns()
        } else {
            area.rows()
        };
        if line < 1. {
            return Err(CellError::Value.into());
        }
        if line > f64::from(lines) {
            return Err(CellError::Reference.into());
        }
        let line = line as u32 - 1;
        let mut keys = area;
        if vertical {
            keys.last.column = keys.first.column;
        } else {
            keys.last.row = keys.first.row;
        }
        let found = self.find(&needle, keys, if sorted { 1. } else { 0. })?;
        let (row, column) = if vertical {
            (found, line)
        } else {
            (line, found)
        };
        let at = At {
            row: area.first.row + row,
            column: area.first.column + column,
        };
        match self.at(area, at) {
            Value::Error(error) => Err(error.into()),
            value => Ok(value),
        }
    }

    /// Where `needle` is in a row or column. `kind` is as in `MATCH`: 0 for the first equal one,
    /// 1 for the last that is not larger, -1 for the last that is not smaller.
    // shortcut: goes through sorted areas in order, search them in halves as Excel does when the results on unsorted ones matter
    fn find(&self, needle: &Value, area: Area, kind: f64) -> Result<u32> {
        let needle = match needle {
            Value::Empty => &Value::Number(0.),
            needle => needle,
        };
        let pattern = match needle {
            Value::Text(text) if kind == 0. => Some(Pattern::new(text)),
            _ => None,
        };
        let mut found = None;
        for (at, value) in self.cells(area) {
            if rank(value) != rank(needle) {
                continue;
            }
            let order = compare(value, needle);
            let here = Some(at.row - area.first.row + at.column - area.first.column);
            if kind == 0. {
                let is_match = match (&pattern, value) {
                    (Some(pattern), Value::Text(text)) => pattern.matches(text),
                    _ => order.is_eq(),
                };
                if is_match {
                    found = here;
                    break;
                }
            } else {
                let is_past = if kind > 0. {
                    order.is_gt()
                } else {
                    order.is_lt()
                };
                if is_past {
                    break;
                }
                found = here;
            }
        }
        found.ok_or(CellError::NotAvailable.into())
    }

    fn serial(&self, year: f64, month: f64, day: f64) -> Result<f64> {
        let year = if (0. ..1900.).contains(&year) {
            year + 1900.
        } else {
            year
        };
        if !(1900. ..10000.).contains(&year) || month.abs() > 1e5 || day.abs() > 1e7 {
            return Err(CellError::Number.into());
        }
        let months = year as i64 * 12 + month as i64 - 1;
        let first = days(months.div_euclid(12), months.rem_euclid(12) + 1, 1);
        let day = first + day as i64 - 1;
        let serial = if self.book.from_1904 {
            day - days(1904, 1, 1)
        } else {
            let serial = day - days(1899, 12, 30);
            // Excel has a February 29 in 1900.
            serial - i64::from(serial < 61)
        };
        if (0..=2_958_465).contains(&serial) {
            Ok(serial as f64)
        } else {
            Err(CellError::Number.into())
        }
    }

    fn date(&self, serial: f64) -> Result<(i64, i64, i64)> {
        date(serial, self.book.from_1904).ok_or(CellError::Number.into())
    }
}

/// Year, month and day of a date in a workbook.
pub(crate) fn date(serial: f64, from_1904: bool) -> Option<(i64, i64, i64)> {
    let serial = serial.floor();
    if !(0. ..=2_958_465.).contains(&serial) {
        return None;
    }
    let serial = serial as i64;
    Some(match serial {
        _ if from_1904 => civil(serial + days(1904, 1, 1)),
        0 => (1900, 1, 0),
        60 => (1900, 2, 29),
        _ => civil(serial + days(1899, 12, 30) + i64::from(serial < 60)),
    })
}

/// Days since 1970-01-01 in the Gregorian calendar, with years that start in March.
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

/// The reverse of `days`.
fn civil(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn cell_count(area: Area) -> f64 {
    f64::from(area.rows()) * f64::from(area.columns())
}

fn finite(n: f64) -> Result<Value> {
    if n.is_finite() {
        Ok(Value::Number(n))
    } else {
        Err(CellError::Number.into())
    }
}

fn non_zero(n: f64) -> Result<f64> {
    if n == 0. {
        Err(CellError::DivideByZero.into())
    } else {
        Ok(n)
    }
}

fn power(a: f64, b: f64) -> Result<Value> {
    if a == 0. && b == 0. {
        return Err(CellError::Number.into());
    }
    if a == 0. && b < 0. {
        return Err(CellError::DivideByZero.into());
    }
    finite(a.powf(b))
}

fn average(numbers: &[f64]) -> Result<Value> {
    let count = non_zero(numbers.len() as f64)?;
    finite(numbers.iter().sum::<f64>() / count)
}

/// Excel shows and compares 15 digits.
pub(crate) fn digits_15(n: f64) -> f64 {
    format!("{n:.14e}").parse().unwrap_or(n)
}

pub(crate) fn rounded(n: f64, digits: f64, round: fn(f64) -> f64) -> f64 {
    if digits > 300. {
        return n;
    }
    // Dividing by a whole power of ten is exact more often than multiplying by its inverse.
    let scale = 10f64.powf(digits.abs());
    let scaled = if digits < 0. { n / scale } else { n * scale };
    if !scaled.is_finite() {
        return n;
    }
    // 1.005 is stored as slightly less, but still rounds up to 1.01.
    let whole = round(digits_15(scaled));
    if whole == 0. {
        0.
    } else if digits < 0. {
        whole * scale
    } else {
        whole / scale
    }
}

pub(crate) fn plain_number(text: &str) -> Option<f64> {
    let text = text.trim();
    // Rust also reads `inf` and `nan`.
    let is_plain = text.starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c))
        && text.ends_with(|c: char| c.is_ascii_digit() || c == '.');
    text.parse()
        .ok()
        .filter(|n: &f64| is_plain && n.is_finite())
}

fn to_number(value: &Value) -> Result<f64> {
    match value {
        Value::Empty => Ok(0.),
        Value::Number(n) => Ok(*n),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::Error(error) => Err((*error).into()),
        Value::Text(text) => match plain_number(text) {
            Some(n) => Ok(n),
            // May be a date, a percentage or an amount of money in the user's language.
            None if text.contains(char::is_numeric) => Err(Stop::Unsupported),
            None => Err(CellError::Value.into()),
        },
    }
}

fn to_text(value: &Value) -> Result<String> {
    match value {
        Value::Empty => Ok(String::new()),
        Value::Text(text) => Ok(text.to_string()),
        Value::Bool(b) => Ok(if *b { "TRUE" } else { "FALSE" }.into()),
        Value::Error(error) => Err((*error).into()),
        Value::Number(n) if *n == 0. => Ok("0".into()),
        Value::Number(n) if (1e-4..1e15).contains(&n.abs()) => Ok(digits_15(*n).to_string()),
        // May be written with an exponent.
        Value::Number(_) => Err(Stop::Unsupported),
    }
}

fn to_truth(value: &Value) -> Result<bool> {
    match value {
        Value::Bool(b) => Ok(*b),
        Value::Text(text) if text.eq_ignore_ascii_case("true") => Ok(true),
        Value::Text(text) if text.eq_ignore_ascii_case("false") => Ok(false),
        Value::Text(_) => Err(CellError::Value.into()),
        other => Ok(to_number(other)? != 0.),
    }
}

/// Numbers sort before text, and text before truth values.
fn rank(value: &Value) -> u8 {
    match value {
        Value::Empty => 0,
        Value::Number(_) => 1,
        Value::Text(_) => 2,
        Value::Bool(_) => 3,
        Value::Error(_) => 4,
    }
}

// shortcut: text is sorted by character, use the collation of ICU when order between languages and signs matters
fn compare(a: &Value, b: &Value) -> Ordering {
    let blank = |other: &Value| match other {
        Value::Text(_) => Value::Text("".into()),
        Value::Bool(_) => Value::Bool(false),
        _ => Value::Number(0.),
    };
    match (a, b) {
        (Value::Empty, Value::Empty) => Ordering::Equal,
        (Value::Empty, b) => compare(&blank(b), b),
        (a, Value::Empty) => compare(a, &blank(a)),
        (Value::Number(a), Value::Number(b)) => {
            (digits_15(*a) + 0.).total_cmp(&(digits_15(*b) + 0.))
        }
        (Value::Text(a), Value::Text(b)) => a.to_lowercase().cmp(&b.to_lowercase()),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (a, b) => rank(a).cmp(&rank(b)),
    }
}

/// Text in which `*` stands for any text, `?` for one character and `~` for the next one as it is.
struct Pattern(Vec<Piece>);

#[derive(PartialEq)]
enum Piece {
    Any,
    One,
    Exactly(char),
}

impl Pattern {
    fn new(text: &str) -> Self {
        let text = text.to_lowercase();
        let mut chars = text.chars().peekable();
        let mut pieces = Vec::new();
        while let Some(c) = chars.next() {
            pieces.push(match c {
                '*' => Piece::Any,
                '?' => Piece::One,
                '~' => Piece::Exactly(chars.next_if(|c| "*?~".contains(*c)).unwrap_or('~')),
                c => Piece::Exactly(c),
            });
        }
        Self(pieces)
    }

    fn matches(&self, text: &str) -> bool {
        let text: Vec<char> = text.to_lowercase().chars().collect();
        let (mut i, mut p) = (0, 0);
        // The last `*` and where the text after it was tried.
        let mut retry = None;
        while i < text.len() {
            match self.0.get(p) {
                Some(Piece::Any) => {
                    retry = Some((p, i));
                    p += 1;
                    continue;
                }
                Some(Piece::One) => {}
                Some(Piece::Exactly(c)) if *c == text[i] => {}
                _ => {
                    let Some((star, from)) = retry else {
                        return false;
                    };
                    retry = Some((star, from + 1));
                    (p, i) = (star + 1, from + 1);
                    continue;
                }
            }
            i += 1;
            p += 1;
        }
        self.0[p..].iter().all(|piece| *piece == Piece::Any)
    }
}

/// A condition such as `">=10"` or `"kim*"`.
struct Criterion {
    operator: Operator,
    value: Value,
    pattern: Option<Pattern>,
}

impl Criterion {
    fn new(value: &Value) -> Result<Self> {
        use Operator::*;
        let Value::Text(text) = value else {
            let value = match value {
                Value::Empty => Value::Number(0.),
                value => value.clone(),
            };
            return Ok(Self {
                operator: Equal,
                value,
                pattern: None,
            });
        };
        let operators = [
            ("<=", LessOrEqual),
            (">=", GreaterOrEqual),
            ("<>", NotEqual),
            ("<", Less),
            (">", Greater),
            ("=", Equal),
        ];
        let found = operators.into_iter().find(|(s, _)| text.starts_with(s));
        let (sign, operator) = found.unwrap_or(("", Equal));
        let rest = &text[sign.len()..];
        let is_like_date = |c: char| c.is_ascii_digit() || "-/:.,% ".contains(c);
        let value = if let Some(n) = plain_number(rest) {
            Value::Number(n)
        } else if rest.is_empty() && !sign.is_empty() {
            Value::Empty
        } else if rest.eq_ignore_ascii_case("true") || rest.eq_ignore_ascii_case("false") {
            Value::Bool(rest.eq_ignore_ascii_case("true"))
        } else if CellError::starting(rest).is_some()
            || (rest.contains(|c: char| c.is_ascii_digit()) && rest.chars().all(is_like_date))
        {
            return Err(Stop::Unsupported);
        } else {
            Value::Text(rest.into())
        };
        let is_equality = matches!(operator, Equal | NotEqual);
        let pattern = match &value {
            Value::Text(text) if is_equality => Some(Pattern::new(text)),
            _ => None,
        };
        Ok(Self {
            operator,
            value,
            pattern,
        })
    }

    fn matches(&self, value: &Value) -> bool {
        let is_equal = match (&self.pattern, value) {
            (Some(pattern), Value::Text(text)) => pattern.matches(text),
            // `""` as a condition finds empty cells.
            (Some(pattern), Value::Empty) => pattern.0.is_empty(),
            (Some(_), _) => false,
            (None, Value::Text(text)) if matches!(self.value, Value::Number(_)) => {
                plain_number(text).is_some_and(|n| Value::Number(n) == self.value)
            }
            (None, value) => {
                rank(value) == rank(&self.value) && compare(value, &self.value).is_eq()
            }
        };
        let order = (rank(value) == rank(&self.value)).then(|| compare(value, &self.value));
        match self.operator {
            Operator::Equal => is_equal,
            Operator::NotEqual => !is_equal,
            Operator::Less => order.is_some_and(Ordering::is_lt),
            Operator::LessOrEqual => order.is_some_and(Ordering::is_le),
            Operator::Greater => order.is_some_and(Ordering::is_gt),
            _ => order.is_some_and(Ordering::is_ge),
        }
    }
}
