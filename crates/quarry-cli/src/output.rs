//! Printing: the kernel's JSON and tables (`windlass_cli::output`), and
//! result cells.

use serde_json::Value;
pub use windlass_cli::output::table;

/// A cell as text: strings bare, `NULL` for null, JSON otherwise. Long
/// cells are cut.
pub fn cell(value: &Value) -> String {
    let text = match value {
        Value::Null => "NULL".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let text = text.replace(['\n', '\r', '\t'], " ");
    if text.chars().count() > 60 {
        let cut: String = text.chars().take(59).collect();
        format!("{cut}…")
    } else {
        text
    }
}
