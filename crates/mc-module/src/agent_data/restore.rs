//! End move work recorded in a backup without its journal or snapshot files.

use std::collections::BTreeSet;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection, OptionalExtension};

use crate::{move_batches, retire::rows, store::Store};

use super::{busy::MOVE_RESERVATION, install, journal, moved, outgoing, source};

pub(crate) fn settle(
    conn: &mut Connection,
    store: &Store,
    releases: &[journal::SessionEntry],
    omitted_key: &str,
    check_stop: impl Fn() -> Result<(), crate::restore::Stopped>,
) -> Result<BTreeSet<(String, String)>, Box<dyn std::error::Error + Send + Sync>> {
    let reserved: BTreeSet<_> = releases
        .iter()
        .filter_map(|entry| Some(moved::reservation(&entry.released.as_ref()?.cut)))
        .collect();
    let plans: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT names.value FROM schema_migrations_meta idx,
            json_each(CASE WHEN json_valid(idx.value) THEN idx.value ELSE '[]' END) names
         WHERE idx.key >= ?1 AND idx.key < 'retire_plan;' AND names.value GLOB (?2 || '*')",
        )?
        .query_map(params![rows::PLAN_PREFIX, install::KEY_PREFIX], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    let saved: Option<String> = conn
        .query_row(
            "SELECT value FROM context_store_meta WHERE key = ?1",
            [omitted_key],
            |row| row.get(0),
        )
        .optional()?;
    let mut omitted: BTreeSet<_> = saved
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    for plan in plans {
        check_stop()?;
        let [cut, harness, session]: [String; 3] =
            serde_json::from_str(&plan[install::KEY_PREFIX.len()..])?;
        if let Err(error) = finish_install(conn, store, &plan, &cut, &harness, &session) {
            // Record the omission with the claim removal. If take-over stops
            // here, there is no longer an install plan to explain it on replay.
            omitted.insert((harness.clone(), session.clone()));
            let tx = conn.transaction()?;
            discard_install(&tx, &plan, &session)?;
            tx.execute(
                "INSERT OR REPLACE INTO context_store_meta(key, value) VALUES (?1, ?2)",
                params![omitted_key, serde_json::to_string(&omitted)?],
            )?;
            tx.commit()?;
            tracing::warn!(%cut, %harness, %session, %error,
                "ck-mc: the backup was made while the session was arriving; some of its older summaries may be missing");
        }
    }
    let keys: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT reserved_stage_key FROM memory_pending_facts
         WHERE state = 'in_flight' AND reserved_stage_key GLOB (?1 || '*')",
        )?
        .query_map([MOVE_RESERVATION], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for key in keys.into_iter().filter(|key| !reserved.contains(key)) {
        check_stop()?;
        source::release_reservation(conn, &key)?;
    }
    // The local journal will keep only releases. A restored source freeze
    // must not keep an outgoing hold after its facts were handed back.
    let contents = journal::Contents {
        sessions: releases.to_vec(),
        ..Default::default()
    };
    outgoing::reconcile(conn, &contents)?;
    Ok(omitted)
}

fn finish_install(
    conn: &mut Connection,
    store: &Store,
    plan: &str,
    cut: &str,
    harness: &str,
    session: &str,
) -> Result<(), String> {
    let record = move_batches::record(conn, plan)?;
    let unstarted = match record.as_ref().map(|record| record["state"].as_str()) {
        None | Some(Some("staging")) => true,
        Some(Some("applying")) => record.as_ref().unwrap()["next"].as_u64() == Some(0),
        Some(Some("done")) => false,
        _ => return Err("unrecognized install progress".into()),
    };
    if unstarted {
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        discard_install(&tx, plan, session)?;
        return tx.commit().map_err(|error| error.to_string());
    }
    move_batches::validate_runner_resume(conn, plan, record.as_ref().unwrap())?;
    if !install::resume(conn, plan)? {
        return Err("an install's write plan is missing".into());
    }
    // The cursor is keyed like the context rows, without a runner. Clear
    // every view of those replaced rows, using the normal move's state clear.
    for (runner, saved_harness) in store.session_holders(session)? {
        if saved_harness == harness {
            store.clear_session(&SessionRef::new(runner, harness, session))?;
        }
    }
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    install::release_chat(&tx, harness, session, cut, plan)?
        .ok_or("the completed install record is missing")?;
    tx.commit().map_err(|error| error.to_string())
}

fn discard_install(conn: &Connection, plan: &str, session: &str) -> Result<(), String> {
    install::unclaim(conn, session, plan)?;
    let stem = format!("{}{plan}", move_batches::BATCH_PREFIX);
    conn.execute(
        "DELETE FROM schema_migrations_meta WHERE key = ?1 OR (key >= ?2 AND key < ?3)",
        params![plan, format!("{stem}:"), format!("{stem};")],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}
