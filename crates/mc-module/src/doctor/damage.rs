use std::path::Path;
use std::time::Instant;

use cortexkit_doctor::{Evidence, EvidenceValue, Finding, Severity};
use rusqlite::{Connection, ErrorCode};

use crate::storage_paths::{CONTEXT_DB, SESSION_DB};

use super::files::DataDir;
use super::stores::table_code;
use super::{code, count, evidence, finding, path_evidence, Budget, DAMAGE_CHECK_BUDGET};

const MAX_TABLE_NAMES: usize = 10;

#[derive(Default)]
pub(super) struct StoreDamage {
    damaged: u64,
    names: Vec<String>,
    not_checked: u64,
    inventory_failed: bool,
    timed_out: bool,
}

impl StoreDamage {
    pub(super) fn after_read(
        &mut self,
        conn: &mut Connection,
        budget: &Budget,
        normal: rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        if let Some(deadline) = budget.damage_deadline() {
            self.inspect(conn, budget, deadline);
            if self.damaged > 0 {
                return Ok(());
            }
        }
        normal
    }

    pub(super) fn found(&self) -> bool {
        self.damaged > 0
    }

    fn inspect(&mut self, conn: &mut Connection, budget: &Budget, deadline: Instant) {
        let deadline = Some(deadline);
        if budget.expired_at(deadline) {
            self.timed_out = true;
            self.not_checked += 1;
        } else {
            self.record(
                "sqlite_schema",
                budget
                    .attach_progress_handler(conn, deadline)
                    .and_then(|()| check_table(conn, "sqlite_schema")),
            );
        }

        // Even when time has run out, list the schema entries to count the
        // remaining work. This reads metadata, not the table or index pages.
        let tables = conn
            .progress_handler(0, None::<fn() -> bool>)
            .and_then(|()| table_names(conn));
        let Ok(tables) = tables else {
            self.inventory_failed = true;
            return;
        };
        if budget.attach_progress_handler(conn, deadline).is_err() {
            self.not_checked += tables.len() as u64;
            return;
        }
        for (i, table) in tables.iter().enumerate() {
            if budget.expired_at(deadline) {
                self.timed_out = true;
                self.not_checked += (tables.len() - i) as u64;
                break;
            }
            self.record(table, check_table(conn, table));
        }
    }

    fn record(&mut self, table: &str, result: rusqlite::Result<bool>) {
        match result {
            Ok(false) => (),
            Ok(true) => {
                self.damaged += 1;
                if self.names.len() < MAX_TABLE_NAMES {
                    let name = table_code(table);
                    self.names
                        .push(if name.is_empty() { "-".into() } else { name });
                }
            }
            Err(error) => {
                self.not_checked += 1;
                self.timed_out |=
                    error.sqlite_error_code() == Some(ErrorCode::OperationInterrupted);
            }
        }
    }
}

pub(super) fn report(
    data: &DataDir,
    sessions: &StoreDamage,
    context: &StoreDamage,
    old: &StoreDamage,
    findings: &mut Vec<Finding>,
) -> Vec<Evidence> {
    let stores = [
        ("sessions", SESSION_DB, sessions),
        ("context", CONTEXT_DB, context),
    ];
    let mut details = Vec::new();
    for (key, file, store) in stores {
        if store.damaged > 0 {
            details.push(count(&format!("{key}_damaged_count"), store.damaged));
            details.push(path_evidence(&format!("{key}_path"), data, Path::new(file)));
        }
    }
    if !details.is_empty() {
        // Share the ten name slots so one store does not crowd out the other.
        details.extend(
            (0..MAX_TABLE_NAMES)
                .flat_map(|i| {
                    stores.into_iter().filter_map(move |(key, _, store)| {
                        store.names.get(i).map(|name| (key, i, name))
                    })
                })
                .take(MAX_TABLE_NAMES)
                .map(|(key, i, name)| code(&format!("{key}_table_{}_code", i + 1), name)),
        );
        findings.push(finding(
            "store.damaged",
            Severity::Error,
            &keep_files(
                "Damaged database",
                context.damaged > 0,
                sessions.damaged > 0,
            ),
            details,
        ));
    }

    let mut incomplete = Vec::new();
    // Damage of the old plugin's database has a finding of its own.
    let all = [sessions, context, old];
    let not_checked: u64 = all.iter().map(|store| store.not_checked).sum();
    if not_checked > 0 {
        incomplete.push(count("damage_tables_not_checked", not_checked));
    }
    let inventory_failed: u64 = all
        .iter()
        .map(|store| u64::from(store.inventory_failed))
        .sum();
    if inventory_failed > 0 {
        incomplete.push(count("damage_inventories_failed", inventory_failed));
    }
    if all.iter().any(|store| store.timed_out) {
        incomplete.push(evidence(
            "damage_budget_ms",
            EvidenceValue::DurationMs(DAMAGE_CHECK_BUDGET.as_secs_f64() * 1000.0),
        ));
    }
    incomplete
}

pub(super) fn keep_files(problem: &str, context: bool, sessions: bool) -> String {
    let files = match (context, sessions) {
        (true, true) => "mc.db and sessions.db",
        (true, false) => CONTEXT_DB,
        (false, true) => SESSION_DB,
        (false, false) => unreachable!("a store finding names an affected file"),
    };
    // A finding's summary holds at most 200 characters.
    format!("{problem}: {files}. This check changed nothing. Run `ck restore` to choose a backup; it shows what would change first. Don't delete the files yourself.")
}

fn table_names(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare(
        "SELECT name FROM main.sqlite_schema
         WHERE type = 'table' AND rootpage > 0 AND name NOT GLOB 'sqlite_*'
         ORDER BY name",
    )?
    .query_map([], |row| row.get(0))?
    .collect()
}

// Checking one table includes its ordinary indexes. Checking the whole
// database would also ask each virtual full-text search table to check its
// text index. Its storage tables are ordinary tables and are checked directly.
fn check_table(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    let quoted = table.replace('\'', "''");
    is_damaged(
        conn.query_row(&format!("PRAGMA main.quick_check('{quoted}')"), [], |row| {
            row.get(0)
        }),
    )
}

// SQLite's messages may include row data. Keep only the verdict.
fn is_damaged(answer: rusqlite::Result<String>) -> rusqlite::Result<bool> {
    match answer {
        Ok(answer) => Ok(answer != "ok"),
        Err(error) if mc_db::startup_error::sqlite_damage_code(&error).is_some() => Ok(true),
        Err(error) => Err(error),
    }
}

#[test]
fn a_check_that_ends_with_an_error_of_damage_found_damage() {
    let ended = |code| {
        is_damaged(Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        )))
    };
    use rusqlite::ffi::{SQLITE_CORRUPT_INDEX, SQLITE_INTERRUPT, SQLITE_IOERR_READ, SQLITE_NOTADB};
    assert!(ended(SQLITE_CORRUPT_INDEX).unwrap());
    assert!(ended(SQLITE_NOTADB).unwrap());
    assert!(ended(SQLITE_IOERR_READ).is_err());
    assert!(ended(SQLITE_INTERRUPT).is_err());
}
