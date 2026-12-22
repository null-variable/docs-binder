//! Compares the values saved in workbooks with calculated ones: `check <file.xlsx>...`
//! Fails when any of them differ.

use std::{env, error::Error, fs, process::ExitCode, time::Instant};

use calc::Graph;

/// Differences and unknown formulas shown per file.
const SHOWN: usize = 10;

fn main() -> Result<ExitCode, Box<dyn Error>> {
    let mut is_same = true;
    for path in env::args().skip(1) {
        let start = Instant::now();
        let book = codec_xlsx::read(fs::read(&path)?)?;
        let read = start.elapsed();
        let graph = Graph::new(&book);
        let check = graph.check(&book);
        println!(
            "{path}: read in {read:.2?}, {} same, {} different, {} not known, checked in {:.2?}",
            check.same,
            check.different.len(),
            check.unknown.len(),
            start.elapsed() - read,
        );
        for (place, saved, value) in check.different.iter().take(SHOWN) {
            let sheet = &book.sheets[place.sheet];
            let formula = &sheet.formulas[&place.at].text;
            println!(
                "  {}!{} ={formula}: {saved:?}, not {value:?}",
                sheet.name, place.at
            );
        }
        for place in check.unknown.iter().take(SHOWN) {
            let sheet = &book.sheets[place.sheet];
            let formula = &sheet.formulas[&place.at].text;
            println!("  {}!{} ={formula}: not known", sheet.name, place.at);
        }
        is_same &= check.different.is_empty();
    }
    Ok(if is_same {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
