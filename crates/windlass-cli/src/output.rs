//! Printing command output: JSON (`--json`, `call`) and text tables.

use std::io::IsTerminal;

use serde::Serialize;

/// `value` as JSON: pretty on a terminal, one line otherwise.
pub fn json<T: Serialize>(value: &T) -> anyhow::Result<String> {
    Ok(if std::io::stdout().is_terminal() {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    })
}

/// An aligned table: the header, a line of dashes, the rows. Columns are
/// two spaces apart; trailing spaces are trimmed.
pub fn table(header: &[String], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(cell.chars().count());
            }
        }
    }
    let line = |cells: &[String]| {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let pad = widths.get(i).copied().unwrap_or(0);
                format!("{c:<pad$}")
            })
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_owned()
    };
    let mut out = vec![line(header)];
    out.push(
        widths
            .iter()
            .map(|w| "-".repeat(*w))
            .collect::<Vec<_>>()
            .join("  "),
    );
    out.extend(rows.iter().map(|r| line(r)));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_columns() {
        let header = ["ID", "TITLE"].map(String::from);
        let rows = vec![vec!["a.long".to_owned(), "x".to_owned()]];
        assert_eq!(
            table(&header, &rows),
            "ID      TITLE\n------  -----\na.long  x"
        );
    }
}
