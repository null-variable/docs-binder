//! Checks edited workbooks against another app.
//! `edit <from> <to>` changes the numbers of all workbooks in a folder and saves them in another.
//! `edit same <a> <b>` fails when the cells of two such folders differ.

use std::{env, error::Error, fs, path::Path, process::ExitCode};

use calc::Editor;
use codec_xlsx::Xlsx;
use model::grid::{At, Place, Value};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> Result<ExitCode> {
    let args: Vec<_> = env::args().skip(1).collect();
    match &args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["same", a, b] => same(a.as_ref(), b.as_ref()),
        [from, to] => edit(from.as_ref(), to.as_ref()),
        _ => Err("edit <from> <to>, or edit same <a> <b>".into()),
    }
}

fn edit(from: &Path, to: &Path) -> Result<ExitCode> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let mut file = Xlsx::open(fs::read(entry.path())?)?;
        let mut edits = Vec::new();
        for (sheet, content) in file.book().sheets.iter().enumerate() {
            let (rows, columns) = content.size();
            for row in 0..rows {
                for column in 0..columns {
                    let at = At { row, column };
                    if let Value::Number(n) = content.value(at)
                        && !content.formulas.contains_key(&at)
                        && !content.is_locked(at)
                    {
                        edits.push((Place { sheet, at }, (n + 1.).to_string()));
                    }
                }
            }
            // Not `SUM`: LibreOffice adds truth values in cells, Excel does not.
            for (row, text) in (rows..).zip(["한글 <&> \"x\" ", "=COUNTA(A1:C1)&\"<\""]) {
                // Formulas may read whole columns, so a used one could make a circle.
                let column = columns.max(3);
                let at = At { row, column };
                edits.push((Place { sheet, at }, text.to_owned()));
            }
        }
        let mut editor = Editor::new(file.book().clone());
        let name = entry.file_name();
        let entered = editor.enter(&edits);
        entered.map_err(|e| format!("{}: {e}", name.display()))?;
        fs::write(to.join(entry.file_name()), file.save(editor.book())?)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn same(a: &Path, b: &Path) -> Result<ExitCode> {
    let (mut compared, mut different) = (0, 0);
    for entry in fs::read_dir(a)? {
        let name = entry?.file_name();
        let read =
            |folder: &Path| -> Result<_> { Ok(codec_xlsx::read(fs::read(folder.join(&name))?)?) };
        let (a, b) = (read(a)?, read(b)?);
        if a.sheets.len() != b.sheets.len() {
            return Err(format!("{}: not the same sheets", name.display()).into());
        }
        for (a, b) in a.sheets.iter().zip(&b.sheets) {
            let (rows, columns) = (a.size().0.max(b.size().0), a.size().1.max(b.size().1));
            for row in 0..rows {
                for column in 0..columns {
                    let at = At { row, column };
                    let (a_value, b_value) = (a.value(at), b.value(at));
                    let is_same = match (&a_value, &b_value) {
                        (Value::Number(a), Value::Number(b)) => {
                            (a - b).abs() <= a.abs().max(b.abs()) * 1e-12
                        }
                        (Value::Empty, Value::Text(text)) | (Value::Text(text), Value::Empty) => {
                            text.is_empty()
                        }
                        (a, b) => a == b,
                    };
                    compared += 1;
                    if !is_same {
                        different += 1;
                        let name = name.display();
                        println!("{name} {}!{at}: {a_value:?}, {b_value:?}", a.name);
                    }
                }
            }
        }
    }
    println!("{compared} cells compared, {different} different");
    Ok(if compared > 0 && different == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
