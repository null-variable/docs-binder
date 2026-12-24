//! Places the cells of a sheet that are visible in an area, such as a tile.

use std::collections::BTreeMap;

use model::{
    Align, ParagraphFormat,
    grid::{At, Cell, CellStyle, MAX_COLUMNS, MAX_ROWS, Sheet, Sizes, Value, Vertical, Workbook},
};

use crate::{
    Line, Shaped, TWIP, find,
    fonts::Fonts,
    pages::{Item, Page},
};

/// A pixel at 96 dpi.
const PIXEL: i32 = 75;
/// Room between the sides of a cell and its text.
const PADDING: i32 = 2 * PIXEL;
const GRIDLINE: u32 = 0xd9d9d9;
const WHITE: u32 = 0xffffff;
/// How far text goes on over empty cells.
const REACH: i32 = 20 * 7200;
/// Wide enough for any text on one line.
const UNLIMITED: i32 = i32::MAX / 4;

/// Left or top edge and size, from the corner of the area.
type Span = (i32, i32);

struct Grid<'a> {
    book: &'a Workbook,
    sheet: &'a Sheet,
    origin: (u64, u64),
    /// Merged areas that reach into the visible cells.
    merged: Vec<(At, At)>,
}

/// Lays out what is visible from `origin`, the distance from the top left corner of the sheet.
pub fn area(
    book: &Workbook,
    sheet: &Sheet,
    origin: (u64, u64),
    size: (i32, i32),
    fonts: &mut Fonts,
) -> Page {
    let mut page = Page {
        width: size.0,
        height: size.1,
        items: Vec::new(),
    };
    let visible = |sizes: &Sizes, start: u64, size: i32, count: u32| {
        let first = sizes.at(start / TWIP as u64);
        let end = start + size.max(1) as u64 - 1;
        (first < count).then(|| (first, sizes.at(end / TWIP as u64).min(count - 1)))
    };
    let columns = visible(&sheet.columns, origin.0, size.0, MAX_COLUMNS);
    let rows = visible(&sheet.rows, origin.1, size.1, MAX_ROWS);
    let (Some(columns), Some(rows)) = (columns, rows) else {
        return page;
    };
    let first = At {
        row: rows.0,
        column: columns.0,
    };
    let last = At {
        row: rows.1,
        column: columns.1,
    };
    // shortcut: every merged area is looked at, index them by row when a sheet has very many
    let merged = sheet.merged.iter().copied().filter(|(from, to)| {
        from.row <= last.row
            && to.row >= first.row
            && from.column <= last.column
            && to.column >= first.column
    });
    let grid = Grid {
        book,
        sheet,
        origin,
        merged: merged.collect(),
    };
    if sheet.has_gridlines {
        grid.lines(first, last, size, &mut page.items);
    }

    let mut texts = Vec::new();
    for (at, cell) in sheet.cells(first, last) {
        if grid.merged_at(at).is_some() {
            continue;
        }
        let (x, y) = (grid.column(at.column), grid.row(at.row));
        if let Some(color) = grid.style(cell).and_then(|s| s.fill) {
            page.items.push(rule(x, y, color));
        }
        texts.push((at, x, y));
    }
    for &(from, to) in &grid.merged {
        let join = |a: Span, b: Span| (a.0, b.0 + b.1 - a.0);
        let x = join(grid.column(from.column), grid.column(to.column));
        let y = join(grid.row(from.row), grid.row(to.row));
        let style = sheet.cell(from).and_then(|cell| grid.style(cell));
        page.items.push(match style.and_then(|s| s.fill) {
            Some(color) => rule(x, y, color),
            // Hides the lines inside, but not the one around the area.
            None => rule((x.0, x.1 - PIXEL), (y.0, y.1 - PIXEL), WHITE),
        });
        texts.push((from, x, y));
    }
    // Text from the next cells to the left and right may reach into the area.
    let reach = REACH as u64;
    let left = sheet
        .columns
        .at(origin.0.saturating_sub(reach) / TWIP as u64);
    let right = origin.0 + size.0.max(0) as u64 + reach;
    let right = sheet.columns.at(right / TWIP as u64).min(MAX_COLUMNS - 1);
    let mut outside = |from: u32, to: u32, keeps_first: bool| {
        if from > to {
            return;
        }
        let corner = |row, column| At { row, column };
        let cells = sheet.cells(corner(first.row, from), corner(last.row, to));
        let mut nearest = BTreeMap::new();
        for (at, _) in cells.filter(|(_, cell)| cell.value != Value::Empty) {
            if keeps_first {
                nearest.entry(at.row).or_insert(at);
            } else {
                nearest.insert(at.row, at);
            }
        }
        for at in nearest.into_values() {
            texts.push((at, grid.column(at.column), grid.row(at.row)));
        }
    };
    if first.column > 0 {
        outside(left, first.column - 1, false);
    }
    outside(last.column + 1, right, true);

    for (at, x, y) in texts {
        page.items.extend(grid.text(at, x, y, fonts));
    }
    page
}

fn rule(x: Span, y: Span, color: u32) -> Item {
    Item::Rule {
        x: x.0,
        y: y.0,
        width: x.1,
        height: y.1,
        color,
    }
}

impl Grid<'_> {
    fn span(sizes: &Sizes, index: u32, origin: u64) -> Span {
        let start = sizes.start(index) as i64 * i64::from(TWIP) - origin as i64;
        let start = start.clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4));
        (start as i32, sizes.size(index) as i32 * TWIP)
    }

    fn column(&self, index: u32) -> Span {
        Self::span(&self.sheet.columns, index, self.origin.0)
    }

    fn row(&self, index: u32) -> Span {
        Self::span(&self.sheet.rows, index, self.origin.1)
    }

    fn style(&self, cell: &Cell) -> Option<&CellStyle> {
        self.book.styles.get(cell.style as usize)
    }

    fn merged_at(&self, at: At) -> Option<&(At, At)> {
        self.merged.iter().find(|(from, to)| {
            (from.row..=to.row).contains(&at.row) && (from.column..=to.column).contains(&at.column)
        })
    }

    /// The line at the right and bottom of each cell.
    fn lines(&self, first: At, last: At, size: (i32, i32), items: &mut Vec<Item>) {
        for column in first.column..=last.column {
            let (x, width) = self.column(column);
            if width > 0 {
                items.push(rule((x + width - PIXEL, PIXEL), (0, size.1), GRIDLINE));
            }
        }
        for row in first.row..=last.row {
            let (y, height) = self.row(row);
            if height > 0 {
                items.push(rule((0, size.0), (y + height - PIXEL, PIXEL), GRIDLINE));
            }
        }
    }

    fn text(&self, at: At, x: Span, y: Span, fonts: &mut Fonts) -> Option<Item> {
        let cell = self.sheet.cell(at)?;
        if cell.value == Value::Empty || x.1 <= 0 || y.1 <= 0 {
            return None;
        }
        let plain = CellStyle::default();
        let style = self.style(cell).unwrap_or(&plain);
        let shown = calc::show(&cell.value, &style.number, self.book.from_1904);
        let mut format = style.text.clone();
        format.color = shown.color.or(format.color);
        let mut lay_out = |text: &str, width, align| {
            let mut shaped = Shaped::default();
            shaped.text(text, 0, &format, fonts);
            let face = find(fonts, &format, false);
            let empty = shaped.run(&format, face.map(|id| (id, &mut *fonts)));
            let paragraph = ParagraphFormat {
                align,
                ..ParagraphFormat::default()
            };
            shaped.lines(text, &paragraph, width, empty, &[])
        };
        let align = style.align.unwrap_or(match cell.value {
            Value::Number(_) => Align::Right,
            Value::Bool(_) | Value::Error(_) => Align::Center,
            _ => Align::Left,
        });
        let is_text = matches!(cell.value, Value::Text(_));
        let room = (x.1 - 2 * PADDING).max(0);

        // Left and right edge of what the text may cover.
        let (mut left, mut right) = (x.0, x.0 + x.1);
        let (text_left, lines) = if is_text && style.wrap {
            (left + PADDING, lay_out(&shown.text, room, Some(align)))
        } else {
            let text = shown.text.replace(['\r', '\n'], "");
            let mut lines = lay_out(&text, UNLIMITED, None);
            let width = |lines: &[Line]| lines.first().map_or(0, |line| line.end);
            // shortcut: numbers without a format are not rounded to fit, do so when narrow columns are common
            if !is_text && width(&lines) > x.1 {
                let one = width(&lay_out("#", UNLIMITED, None)).max(1);
                lines = lay_out(&"#".repeat((room / one) as usize), UNLIMITED, None);
            }
            let width = width(&lines);
            let start = match align {
                Align::Right => right - PADDING - width,
                Align::Center => left + (x.1 - width) / 2,
                Align::Left | Align::Justify => left + PADDING,
            };
            if is_text && self.merged_at(at).is_none() {
                let is_free = |column| {
                    let at = At { column, ..at };
                    let cell = self.sheet.cell(at);
                    cell.is_none_or(|c| c.value == Value::Empty) && self.merged_at(at).is_none()
                };
                let mut column = at.column;
                while start + width > right && right < x.0 + x.1 + REACH {
                    column += 1;
                    if column >= MAX_COLUMNS || !is_free(column) {
                        break;
                    }
                    right += self.column(column).1;
                }
                let mut column = at.column;
                while start < left && left > x.0 - REACH && column > 0 {
                    column -= 1;
                    if !is_free(column) {
                        break;
                    }
                    left -= self.column(column).1;
                }
            }
            (start, lines)
        };

        let height: i32 = lines.iter().map(|line| line.height).sum();
        let mut top = match style.vertical {
            Vertical::Top => 0,
            Vertical::Middle => (y.1 - height) / 2,
            Vertical::Bottom => y.1 - height,
        };
        // Wrapped text that is too high starts with its first line.
        if lines.len() > 1 {
            top = top.max(0);
        }
        let lines = lines.into_iter().map(|line| {
            let place = (text_left - left, top);
            top += line.height;
            (place.0, place.1, line)
        });
        Some(Item::Box {
            x: left,
            y: y.0,
            width: right - left,
            height: y.1,
            lines: lines.collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cells are 4800 wide and 1500 high. A letter in 10 pt is 500 wide.
    fn book(cells: &[(u32, u32, Value, u32)]) -> Workbook {
        let mut sheet = Sheet::new("a");
        sheet.has_gridlines = false;
        for (row, column, value, style) in cells {
            let at = At {
                row: *row,
                column: *column,
            };
            sheet.set(
                at,
                Cell {
                    value: value.clone(),
                    style: *style,
                },
            );
        }
        let wrapped = CellStyle {
            wrap: true,
            fill: Some(0xff0000),
            vertical: Vertical::Top,
            ..CellStyle::default()
        };
        let centered = CellStyle {
            align: Some(Align::Center),
            ..CellStyle::default()
        };
        Workbook {
            sheets: vec![sheet],
            styles: vec![CellStyle::default(), wrapped, centered],
            ..Workbook::default()
        }
    }

    fn items(book: &Workbook, origin: (u64, u64), size: (i32, i32)) -> Vec<Item> {
        let mut fonts = Fonts::new(fontdb::Database::new());
        area(book, &book.sheets[0], origin, size, &mut fonts).items
    }

    /// Left edge and width of each text box, where its text starts and how many lines it has.
    fn boxes(items: &[Item]) -> Vec<(i32, i32, i32, usize)> {
        let found = items.iter().filter_map(|item| match item {
            Item::Box {
                x, width, lines, ..
            } => Some((*x, *width, x + lines[0].0, lines.len())),
            _ => None,
        });
        found.collect()
    }

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn text_goes_on_over_empty_cells() {
        let long = "a".repeat(15);
        let size = (14400, 1500);
        // 7500 wide: over the next cell, unless there is something in it.
        let free = book(&[(0, 0, text(&long), 0)]);
        assert_eq!(boxes(&items(&free, (0, 0), size)), [(0, 9600, 150, 1)]);
        let blocked = book(&[(0, 0, text(&long), 0), (0, 1, Value::Number(1.), 0)]);
        assert_eq!(
            boxes(&items(&blocked, (0, 0), size)),
            [(0, 4800, 150, 1), (4800, 4800, 8950, 1)]
        );
        // To both sides when centered.
        let centered = book(&[(0, 1, text(&long), 2)]);
        let expected = [(0, 14400, 3450, 1)];
        assert_eq!(boxes(&items(&centered, (0, 0), size)), expected);
        // The cell itself is left or right of the area.
        let moved = boxes(&items(&free, (4800, 0), (4800, 1500)));
        assert_eq!(moved, [(-4800, 9600, -4650, 1)]);
        let moved = boxes(&items(&centered, (0, 0), (4800, 1500)));
        assert_eq!(moved, expected);
    }

    #[test]
    fn numbers_and_wrapped_text_stay_in_their_cell() {
        let size = (4800, 3000);
        let number = book(&[(0, 0, Value::Number(12345678901.), 0)]);
        let found = items(&number, (0, 0), size);
        let Item::Box { lines, .. } = &found[0] else {
            panic!("{found:?}");
        };
        assert_eq!(lines[0].2.range, 0..9);
        let wrapped = book(&[(0, 0, text("aaaaaa aaaaaa"), 1)]);
        let found = items(&wrapped, (0, 0), size);
        assert_eq!(found[0], rule((0, 4800), (0, 1500), 0xff0000));
        assert_eq!(boxes(&found), [(0, 4800, 150, 2)]);
    }

    #[test]
    fn merged_cells_are_one_box() {
        let mut book = book(&[(0, 0, text("a"), 2), (1, 1, text("hidden"), 0)]);
        let at = |row, column| At { row, column };
        book.sheets[0].merged = vec![(at(0, 0), at(1, 1))];
        let expected = |x| [(x, 9600, x + 4550, 1)];
        assert_eq!(
            boxes(&items(&book, (0, 0), (9600, 3000))),
            expected(0),
            "whole"
        );
        // Also where only a part of it is visible.
        assert_eq!(
            boxes(&items(&book, (4800, 1500), (4800, 1500))),
            expected(-4800)
        );
        // Nothing is past the end of the sheet.
        assert!(items(&book, (u64::from(u32::MAX) * 4, 0), (100, 100)).is_empty());
    }
}
