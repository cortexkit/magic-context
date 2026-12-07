//! Audit pre-serve startup on fresh copies of the input databases and
//! journal. The inputs must pass the shared scratch-directory and link checks.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use rusqlite::{params, Connection};
use serde::Serialize;

use super::{
    millis, read_db, selection, timing, Compared, ContextDb, Level, Module, PageRunner, Pair,
    Result, Settings, Snapshot, Store,
};
use crate::agent_data::{journal, journal::MovingState, outgoing};
use crate::store::VIEW_DECISION_RETENTION_MS;

#[derive(Serialize)]
pub(super) struct Audit {
    pub clock_ms: u64,
    pub view_decisions_cutoff_ms: u64,
    pub journal_copy: bool,
    pub longest_hold_ms: f64,
    pub rows: Vec<Delta>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct Delta {
    pub table: &'static str,
    pub key_family: &'static str,
    pub inserted: u64,
    pub updated: u64,
    pub removed: u64,
    pub remaining: u64,
}

struct Effects {
    context_changes: u64,
    session_changes: u64,
    journal_unchanged: bool,
    schema_unchanged: bool,
    longest_hold_ms: f64,
}

type Header = [(i64, i64); 2];

fn header(pair: &Pair) -> Result<Header> {
    let read = |path: &Path| -> Result<_> {
        let conn = read_db(path)?;
        Ok((
            conn.pragma_query_value(None, "schema_version", |r| r.get(0))?,
            conn.pragma_query_value(None, "user_version", |r| r.get(0))?,
        ))
    };
    Ok([read(&pair.context)?, read(&pair.sessions)?])
}

fn journal_bytes(pair: &Pair) -> Result<Option<Vec<u8>>> {
    match std::fs::read(journal::path(&pair.context)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn open(pair: &Pair, runner: PageRunner, clock: u64) -> Result<(Module<PageRunner>, Effects)> {
    let before_header = header(pair)?;
    let before_journal = journal_bytes(pair)?;
    let context_meter = timing::Meter::for_path(&pair.context);
    let session_meter = timing::Meter::for_path(&pair.sessions);
    let db = ContextDb::open(&pair.context)?;
    let store = crate::app_read::with_frozen_now(clock, || Store::open(&pair.sessions))?;
    let session_changes = store.rehearsal_total_changes();
    let mut context_changes = 0;
    let module = crate::start::start(db, &pair.context, false, |db, journal| {
        // Startup has already settled the retire write-blocking triggers
        // and reconciled outgoing hold records. Module construction and
        // the final load of closed chats only read the stores.
        context_changes = db.with_connection(|conn| conn.total_changes());
        Module::with_journal(
            runner,
            Settings::default(),
            Some(db),
            Some(store),
            journal,
            false,
        )
    })?;
    Ok((
        module,
        Effects {
            context_changes,
            session_changes,
            schema_unchanged: before_header == header(pair)?,
            journal_unchanged: before_journal == journal_bytes(pair)?,
            longest_hold_ms: millis(context_meter.result().1.max(session_meter.result().1)),
        },
    ))
}

pub(super) fn open_unchanged(
    pair: &Pair,
    runner: PageRunner,
    clock: u64,
) -> Result<Module<PageRunner>> {
    let (module, effects) = open(pair, runner, clock)?;
    if effects.context_changes != 0
        || effects.session_changes != 0
        || !effects.schema_unchanged
        || !effects.journal_unchanged
    {
        return Err(format!("second startup changed stores: context rows {}, sessions rows {}, schema unchanged {}, journal unchanged {}",
            effects.context_changes, effects.session_changes, effects.schema_unchanged, effects.journal_unchanged).into());
    }
    Ok(module)
}

fn outgoing_rows(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let mut query =
        conn.prepare("SELECT key,value FROM schema_migrations_meta WHERE key>=?1 AND key<?2")?;
    let rows = query.query_map(params![outgoing::PREFIX, "outgoing_hold;"], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn expected_outgoing(conn: &Connection, pair: &Pair) -> Result<BTreeMap<String, String>> {
    let contents = match &pair.journal {
        Some(path) => journal::read(path).map_err(|_| "journal copy is unreadable")?,
        None => journal::Contents::default(),
    };
    let mut keyed = BTreeMap::new();
    for entry in &contents.sessions {
        if crate::retire::rows::closed_chat(conn, &entry.session)? {
            continue;
        }
        let key = outgoing::key(&entry.harness, &entry.session);
        if let Some(moving) = entry
            .moving
            .as_ref()
            .filter(|moving| moving.state == MovingState::Frozen)
        {
            keyed.insert(key, &moving.cut);
        } else if let Some(released) = &entry.released {
            keyed.entry(key).or_insert(&released.cut);
        }
    }
    keyed
        .into_iter()
        .map(|(key, cut)| {
            #[derive(Serialize)]
            struct Hold<'a> {
                version: u8,
                cut: &'a str,
            }
            Ok((key, serde_json::to_string(&Hold { version: 1, cut })?))
        })
        .collect()
}

fn expired(pair: &Pair, cutoff: u64) -> Result<u64> {
    Ok(read_db(&pair.sessions)?.query_row(
        "SELECT COUNT(*) FROM view_decisions WHERE at_ms < ?1",
        [crate::store::bind_unsigned(cutoff)?],
        |row| crate::store::read_unsigned(row, 0),
    )?)
}

/// Compare the raw clone to what real startup produced. Capture the full
/// post-start digest here so the per-chat comparisons reuse it unchanged.
pub(super) fn normalize(
    pair: &Pair,
    runner: PageRunner,
    level: Level,
    names: &[Compared<'_>],
    clock: u64,
    after_open: impl FnOnce(&Pair) -> Result<()>,
) -> Result<(Audit, Snapshot)> {
    let cutoff = clock.saturating_sub(VIEW_DECISION_RETENTION_MS);
    let (prior, expected) = {
        let conn = read_db(&pair.context)?;
        (outgoing_rows(&conn)?, expected_outgoing(&conn, pair)?)
    };
    let to_expire = expired(pair, cutoff)?;
    let raw = Snapshot::read_with_startup_rules(
        pair,
        level,
        &[],
        false,
        "raw startup input",
        Some(cutoff),
    )?;
    let (module, effects) = open(pair, runner, clock)?;
    drop(module);
    after_open(pair)?;
    let normalized = Snapshot::read_with_startup_rules(
        pair,
        level,
        names,
        false,
        "normalized input",
        Some(cutoff),
    )?;
    raw.same_outside_startup(&normalized, level)?;
    if expired(pair, cutoff)? != 0 {
        return Err("startup did not prune every expired view decision".into());
    }
    let actual = outgoing_rows(&read_db(&pair.context)?)?;
    if actual != expected {
        return Err("startup outgoing_hold: rows differ from the journal-derived set".into());
    }
    let added = actual
        .keys()
        .filter(|key| !prior.contains_key(*key))
        .count() as u64;
    let updated = actual
        .iter()
        .filter(|(key, value)| prior.get(*key).is_some_and(|old| old != *value))
        .count() as u64;
    let removed = prior
        .keys()
        .filter(|key| !actual.contains_key(*key))
        .count() as u64;
    if !effects.schema_unchanged
        || !effects.journal_unchanged
        || effects.context_changes != added + updated + removed
        || effects.session_changes != to_expire
    {
        return Err("startup wrote outside the audited maintenance rules".into());
    }
    Ok((
        Audit {
            clock_ms: clock,
            view_decisions_cutoff_ms: cutoff,
            journal_copy: pair.journal.is_some(),
            longest_hold_ms: effects.longest_hold_ms,
            rows: vec![
                Delta {
                    table: "sessions.view_decisions",
                    key_family: "retention_cutoff",
                    inserted: 0,
                    updated: 0,
                    removed: to_expire,
                    remaining: read_db(&pair.sessions)?.query_row(
                        "SELECT COUNT(*) FROM view_decisions",
                        [],
                        |r| crate::store::read_unsigned(r, 0),
                    )?,
                },
                Delta {
                    table: "context.schema_migrations_meta",
                    key_family: "outgoing_hold:",
                    inserted: added,
                    updated,
                    removed,
                    remaining: actual.len() as u64,
                },
            ],
        },
        normalized,
    ))
}

pub(super) fn runner() -> PageRunner {
    PageRunner {
        bytes: Arc::from([]),
        chat: super::SessionRef::new("offline", "offline", "offline"),
        pages: Arc::default(),
    }
}

/// A pre-serve module still constructs Tokio background handles. It does
/// not register them with the daemon or run the serving loop.
pub(super) fn rehearse_pair(pair: Pair, level: Level, clock: u64) -> Result<(Audit, Result<()>)> {
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let run = || -> Result<_> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(async {
                let _serial = super::super::tests::SERIAL.lock().await;
                let (audit, _) = normalize(&pair, runner(), level, &[], clock, |_| Ok(()))?;
                Ok((audit, open_unchanged(&pair, runner(), clock).map(drop)))
            });
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
            result
        };
        let _ = send.send(run());
    });
    match receive.recv_timeout(super::AUDIT_LIMIT) {
        Ok(report) => {
            worker
                .join()
                .map_err(|_| "first-start audit worker panicked")?;
            report
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let _ = worker.join();
            Err("first-start audit worker stopped".into())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err("timed out waiting for the first-start audit and idempotence check".into())
        }
    }
}

#[test]
#[ignore = "audit first startup on two guarded store copies and a journal copy"]
fn harness_switch_rehearse_first_start_on_store_copies() -> Result<()> {
    let scratch = super::operator_scratch()?;
    let home = std::path::PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let raw = selection::inputs(
        &std::env::var("MC_SWITCH_CONTEXT_COPY")?,
        &std::env::var("MC_SWITCH_SESSIONS_COPY")?,
        Some(&std::env::var("MC_SWITCH_JOURNAL_COPY")?),
        &scratch,
        &home,
    )?;
    let report = tempfile::Builder::new()
        .prefix("harness-switch-first-start-")
        .tempdir_in(scratch)?;
    let output = report.keep();
    println!("first-start directory: {}", output.display());
    let copy = raw.copy_to(&output.join("working"))?;
    let level = Level::from_env()?;
    let clock = crate::app_read::now_ms();
    let (audit, second) = rehearse_pair(copy, level, clock)?;
    let path = output.join("first-start.json");
    println!("first startup: {}", serde_json::to_string(&audit)?);
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(
            &serde_json::json!({"first_start":audit, "second_start_unchanged":second.is_ok()}),
        )?,
    )?;
    println!("report: {}", path.display());
    second?;
    std::fs::remove_dir_all(output.join("working"))?;
    Ok(())
}
