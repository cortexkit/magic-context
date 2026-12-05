use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Image {
    file_bytes: u64,
    pragmas: Vec<(String, String)>,
    tables: Vec<Table>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Table {
    name: String,
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn image(path: &Path) -> Image {
    let conn = Connection::open(path).unwrap();
    let pragmas = [
        "page_size",
        "page_count",
        "freelist_count",
        "user_version",
        "application_id",
        "auto_vacuum",
        "encoding",
    ]
    .into_iter()
    .map(|name| {
        let value: rusqlite::types::Value = conn.pragma_query_one(None, name).unwrap();
        (name.to_owned(), format!("{value:?}"))
    })
    .collect();
    let mut list = conn
        .prepare("SELECT name, wr FROM pragma_table_list WHERE schema='main' ORDER BY name")
        .unwrap();
    let tables = list
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })
        .unwrap()
        .map(|table| {
            let (name, without_rowid) = table.unwrap();
            let quoted = crate::move_batches::quoted(&name);
            // Catalog/root pages and shadow tables are included. Keep the
            // actual rowids and order by them; tables without a rowid are
            // ordered by the serialized column values instead.
            let query = if without_rowid {
                format!("SELECT * FROM {quoted}")
            } else {
                format!("SELECT _rowid_, * FROM {quoted} ORDER BY _rowid_")
            };
            let mut statement = conn.prepare(&query).unwrap();
            let columns: Vec<_> = statement.column_names().map(str::to_owned).collect();
            let mut rows = statement
                .query_map([], |row| {
                    (0..columns.len())
                        .map(|i| row.get_ref(i).map(|value| format!("{value:?}")))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            if without_rowid {
                rows.sort_unstable();
            }
            Table {
                name,
                columns,
                rows,
            }
        })
        .collect();
    Image {
        file_bytes: std::fs::metadata(path).unwrap().len(),
        pragmas,
        tables,
    }
}

/// Pin the full readable schema-114 store independently of its physical
/// SQLite layout. The baseline image is captured from the pre-change file.
pub(super) fn assert_finished_context(path: &Path, baseline: &str) {
    let expected: Image = if let Some(base) = std::env::var_os("MC_CAPTURE_RUNNER_CONTEXT_BASE") {
        let expected = image(Path::new(&base));
        let out =
            std::env::var_os("MC_CAPTURE_RUNNER_CONTEXT_OUT").expect("logical context pin output");
        let mut bytes = serde_json::to_vec_pretty(&expected).unwrap();
        bytes.push(b'\n');
        std::fs::write(out, bytes).unwrap();
        expected
    } else {
        serde_json::from_str(baseline).unwrap()
    };
    let actual = image(path);
    assert_eq!(
        actual.file_bytes, expected.file_bytes,
        "finished context.db size"
    );
    assert_eq!(
        actual.pragmas, expected.pragmas,
        "finished context.db file settings"
    );
    let names = |image: &Image| {
        image
            .tables
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&actual),
        names(&expected),
        "finished context.db tables"
    );
    for (actual, expected) in actual.tables.iter().zip(&expected.tables) {
        let name = &actual.name;
        assert_eq!(actual.columns, expected.columns, "{name} columns");
        for (i, (actual, expected)) in actual.rows.iter().zip(&expected.rows).enumerate() {
            assert_eq!(actual, expected, "{name}, ordered row {}", i + 1);
        }
        assert_eq!(
            actual.rows.len(),
            expected.rows.len(),
            "{name}: first missing or extra row at position {}",
            actual.rows.len().min(expected.rows.len()) + 1
        );
    }
}
