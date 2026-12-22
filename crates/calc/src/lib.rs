//! Calculates spreadsheets: reads formulas, follows what depends on what, and works out values.

mod evaluate;
mod format;
mod parse;

use std::collections::{HashMap, HashSet};

use model::grid::{Area, Cell, Place, Value, Workbook};

pub use evaluate::{FUNCTIONS, evaluate};
pub use format::{Shown, show};
pub use parse::{Expr, Operator, ParseError, parse};

/// The formulas of a workbook and the cells they read.
#[derive(Debug, Default)]
pub struct Graph {
    /// `None` for formulas that cannot be read.
    formulas: HashMap<Place, Option<Expr>>,
    /// Formulas that read an area. Large areas are kept whole instead of cell by cell.
    // shortcut: every changed cell is compared with every area, add an index when workbooks with many different areas get slow
    areas: HashMap<Area, Vec<Place>>,
    cells: HashMap<Place, Vec<Place>>,
}

impl Graph {
    pub fn new(book: &Workbook) -> Self {
        let names: Vec<_> = book.sheets.iter().map(|s| s.name.clone()).collect();
        let mut graph = Self::default();
        for (sheet, content) in book.sheets.iter().enumerate() {
            for (at, formula) in &content.formulas {
                let place = Place { sheet, at: *at };
                let expr = parse(formula, sheet, &names).ok();
                if let Some(expr) = &expr {
                    graph.connect(place, expr);
                }
                graph.formulas.insert(place, expr);
            }
        }
        graph
    }

    fn connect(&mut self, place: Place, expr: &Expr) {
        match expr {
            Expr::Area(area) if area.first == area.last => {
                let read = Place {
                    sheet: area.sheet,
                    at: area.first,
                };
                self.cells.entry(read).or_default().push(place);
            }
            Expr::Area(area) => self.areas.entry(*area).or_default().push(place),
            Expr::Negate(inner) | Expr::Plus(inner) | Expr::Percent(inner) => {
                self.connect(place, inner);
            }
            Expr::Binary(_, a, b) => {
                self.connect(place, a);
                self.connect(place, b);
            }
            Expr::Call(_, args) => args.iter().for_each(|arg| self.connect(place, arg)),
            _ => {}
        }
    }

    /// Formulas that read `place`, once for each time they mention it.
    fn readers(&self, place: Place) -> impl Iterator<Item = Place> {
        let areas = self.areas.iter().filter(move |(a, _)| a.contains(place));
        let cells = self.cells.get(&place).into_iter().flatten();
        cells.chain(areas.flat_map(|(_, readers)| readers)).copied()
    }

    /// Calculates the formulas in `changed` and all that depend on `changed`. Returns those whose
    /// value is not known, which keep their last one: they are part of a circle, use something
    /// unsupported, or depend on such a cell.
    pub fn recalculate(&self, book: &mut Workbook, changed: &[Place]) -> Vec<Place> {
        let mut dirty: HashSet<Place> = changed.iter().copied().collect();
        let mut open: Vec<Place> = dirty.iter().copied().collect();
        let mut waiting: HashMap<Place, usize> = HashMap::new();
        while let Some(place) = open.pop() {
            for reader in self.readers(place) {
                *waiting.entry(reader).or_default() += 1;
                if dirty.insert(reader) {
                    open.push(reader);
                }
            }
        }

        let is_ready = |place: &&Place| !waiting.contains_key(place);
        let mut ready: Vec<Place> = dirty.iter().filter(is_ready).copied().collect();
        let mut unknown = HashSet::new();
        while let Some(place) = ready.pop() {
            dirty.remove(&place);
            if let Some(expr) = self.formulas.get(&place) {
                let is_known = !unknown.contains(&place);
                let value = expr.as_ref().filter(|_| is_known);
                match value.and_then(|expr| evaluate(book, expr)) {
                    Some(value) => {
                        let sheet = &mut book.sheets[place.sheet];
                        let style = sheet.cell(place.at).map_or(0, |c| c.style);
                        sheet.set(place.at, Cell { value, style });
                    }
                    None => {
                        unknown.insert(place);
                    }
                }
            }
            for reader in self.readers(place) {
                if unknown.contains(&place) {
                    unknown.insert(reader);
                }
                if let Some(left) = waiting.get_mut(&reader) {
                    *left -= 1;
                    if *left == 0 {
                        ready.push(reader);
                    }
                }
            }
        }
        // What is left waits for itself.
        unknown.extend(dirty);
        let mut unknown: Vec<_> = unknown.into_iter().collect();
        unknown.sort_by_key(|p| (p.sheet, p.at));
        unknown
    }

    /// Calculates every formula from the values in the file and compares the results with those
    /// that the original app saved.
    pub fn check(&self, book: &Workbook) -> Check {
        let mut check = Check::default();
        for (place, expr) in &self.formulas {
            let saved = book.sheets[place.sheet].value(place.at);
            match expr.as_ref().and_then(|expr| evaluate(book, expr)) {
                None => check.unknown.push(*place),
                Some(value) if is_same(&saved, &value) => check.same += 1,
                Some(value) => check.different.push((*place, saved, value)),
            }
        }
        check.unknown.sort_by_key(|p| (p.sheet, p.at));
        check.different.sort_by_key(|(p, ..)| (p.sheet, p.at));
        check
    }
}

#[derive(Debug, Default)]
pub struct Check {
    pub same: usize,
    pub unknown: Vec<Place>,
    /// The saved and the calculated value.
    pub different: Vec<(Place, Value, Value)>,
}

fn is_same(saved: &Value, value: &Value) -> bool {
    match (saved, value) {
        // The last digits depend on the order of additions.
        (Value::Number(a), Value::Number(b)) => (a - b).abs() <= a.abs().max(b.abs()) * 1e-12,
        // Files leave out empty results.
        (Value::Empty, Value::Text(text)) => text.is_empty(),
        _ => saved == value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::grid::{At, CellError, Formula, Sheet};

    fn at(name: &str) -> At {
        let formula = Formula {
            text: name.into(),
            offset: (0, 0),
        };
        match parse(&formula, 0, &[]) {
            Ok(Expr::Area(area)) => area.first,
            other => panic!("{name}: {other:?}"),
        }
    }

    fn place(name: &str) -> Place {
        Place {
            sheet: 0,
            at: at(name),
        }
    }

    fn number(n: f64) -> Value {
        Value::Number(n)
    }

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    fn book(values: &[(&str, Value)], formulas: &[(&str, &str)]) -> Workbook {
        let mut sheet = Sheet::new("Data");
        for (name, value) in values {
            let value = value.clone();
            sheet.set(at(name), Cell { value, style: 0 });
        }
        for (name, formula) in formulas {
            let formula = Formula {
                text: (*formula).into(),
                offset: (0, 0),
            };
            sheet.formulas.insert(at(name), formula);
        }
        Workbook {
            sheets: vec![sheet, Sheet::new("It's 2")],
            ..Workbook::default()
        }
    }

    #[test]
    fn formulas_give_the_values_of_excel() {
        let book = book(
            &[
                ("A1", number(1.)),
                ("A2", number(2.)),
                ("A3", number(3.)),
                ("B1", text("apple")),
                ("B2", text("Pear")),
                ("B3", text("plum")),
                ("C1", Value::Bool(true)),
                ("C2", text("7")),
                ("C3", Value::Error(CellError::NotAvailable)),
            ],
            &[],
        );
        let names: Vec<_> = book.sheets.iter().map(|s| s.name.clone()).collect();
        let result = |formula: &str| {
            let formula = Formula {
                text: formula.into(),
                offset: (0, 0),
            };
            parse(&formula, 0, &names)
                .ok()
                .and_then(|e| evaluate(&book, &e))
        };
        let numbers = [
            ("1+2*3", 7.),
            ("-2^2", 4.),
            ("2^3^2", 64.),
            ("50%*4", 2.),
            ("SUM(A1:A3, 4)", 10.),
            ("SUM(A:A)", 6.),
            ("SUM(A1:C2)", 3.),
            ("Data!A2+'It''s 2'!A1", 2.),
            ("A9", 0.),
            ("C2+1", 8.),
            ("AVERAGE($A$1:A3)", 2.),
            ("COUNT(A1:C3)", 3.),
            ("COUNTA(A1:C3)", 9.),
            ("COUNTBLANK(A1:A5)", 2.),
            ("COUNTIF(A1:A3,\">=2\")", 2.),
            ("COUNTIF(B1:B3,\"p*\")", 2.),
            ("SUMIF(B1:B3,\"pear\",A1:A3)", 2.),
            ("VLOOKUP(2.5,A1:B3,1)", 2.),
            ("MATCH(\"PLUM\",B1:B3,0)", 3.),
            ("INDEX(A1:A3,2)", 2.),
            ("ROUND(1.005,2)", 1.01),
            ("ROUND(-2.5,0)", -3.),
            ("ROUNDDOWN(1234,-2)", 1200.),
            ("MOD(-3,2)", 1.),
            ("INT(-1.5)", -2.),
            ("IF(A1>1,1)+0", 0.),
            ("IF(FALSE(),1,2)+true( )", 3.),
            ("IFERROR(1/0,5)", 5.),
            ("IFNA(C3,6)", 6.),
            ("DATE(1900,3,1)", 61.),
            ("DATE(2024,14,1)", 45689.),
            ("YEAR(45689)", 2025.),
            ("DAY(60)", 29.),
            ("LEN(\"한😀\")", 3.),
        ];
        for (formula, expected) in numbers {
            assert_eq!(result(formula), Some(number(expected)), "{formula}");
        }
        assert_eq!(result("\"a\"\"b\"&1.5&TRUE"), Some(text("a\"b1.5TRUE")));
        // Only the last step is taken for 0.
        assert_eq!(result("0.1+0.2-0.3"), Some(number(0.)));
        assert_ne!(result("(0.1+0.2-0.3)*1"), Some(number(0.)));
        assert_eq!(result("1E-20-0"), Some(number(1e-20)));
        assert_eq!(result("VLOOKUP(3,A1:B3,2,FALSE)"), Some(text("plum")));
        assert_eq!(result("MID(\"abcdef\",2,3)"), Some(text("bcd")));
        assert_eq!(result("TRIM(\"  a   b \")"), Some(text("a b")));
        assert_eq!(result("\"A\"=\"a\""), Some(Value::Bool(true)));
        assert_eq!(result("AND(A1,C1)"), Some(Value::Bool(true)));
        let errors = [
            ("1/0", CellError::DivideByZero),
            ("SUM(C1:C3)", CellError::NotAvailable),
            ("\"x\"+1", CellError::Value),
            ("SQRT(-1)", CellError::Number),
            ("A1+#REF!", CellError::Reference),
        ];
        for (formula, error) in errors {
            assert_eq!(result(formula), Some(Value::Error(error)), "{formula}");
        }
        // Not known instead of wrong.
        for formula in ["NOW()", "\"1/2\"+1", "A1:A3+1", "Total*2", "1+", "SUM(1"] {
            assert_eq!(result(formula), None, "{formula}");
        }
        let deep = "(".repeat(100_000);
        assert_eq!(result(&deep), None);
        assert_eq!(result(&"-".repeat(100_000)), None);
        assert_eq!(result(&vec!["1"; 100_000].join("+")), None);
    }

    #[test]
    fn shared_formulas_move_their_references() {
        let parsed = |text: &str, offset| {
            let text = text.into();
            parse(&Formula { text, offset }, 0, &[]).unwrap()
        };
        assert_eq!(parsed("A1+$A$1+B$2", (2, 1)), parsed("B3+$A$1+C$2", (0, 0)));
        let outside = Expr::Error(CellError::Reference);
        assert_eq!(parsed("A1", (-1, 0)), outside);
    }

    #[test]
    fn only_what_depends_on_a_change_is_calculated() {
        let mut book = book(
            &[("A1", number(1.)), ("A2", number(2.)), ("D1", number(99.))],
            &[
                ("B1", "SUM(A1:A2)"),
                ("B2", "B1*2+B1"),
                ("C1", "B2+A1"),
                ("D1", "A3+1"),
                ("E1", "NOW()+A1"),
                ("E2", "E1+1"),
                ("F1", "F2+A1"),
                ("F2", "F1"),
            ],
        );
        let graph = Graph::new(&book);
        let value = number(10.);
        book.sheets[0].set(at("A1"), Cell { value, style: 0 });
        let unknown = graph.recalculate(&mut book, &[place("A1")]);
        let value = |name| book.sheets[0].value(at(name));
        assert_eq!(value("B1"), number(12.));
        assert_eq!(value("B2"), number(36.));
        assert_eq!(value("C1"), number(46.));
        // Does not depend on A1, so the value from the file stays.
        assert_eq!(value("D1"), number(99.));
        assert_eq!(unknown, ["E1", "F1", "E2", "F2"].map(place));
        assert_eq!(value("E2"), Value::Empty);
    }

    #[test]
    fn saved_values_are_compared_with_calculated_ones() {
        let book = book(
            &[("A1", number(0.3)), ("A2", number(5.)), ("A3", number(1.))],
            &[("A1", "0.1+0.2"), ("A2", "2+2"), ("A3", "NOW()")],
        );
        let check = Graph::new(&book).check(&book);
        assert_eq!(check.same, 1);
        assert_eq!(check.unknown, [place("A3")]);
        assert_eq!(check.different, [(place("A2"), number(5.), number(4.))]);
    }
}
