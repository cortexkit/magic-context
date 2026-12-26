//! Read the tag floor before the runner assigns new numbers during install.

use std::{path::Path, sync::Arc};

use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde_json::json;

use super::harness_map::stored_harnesses;
use super::old_store::{self, OldStoreRead};
use super::wire::{CheckParams, CheckReply, Source, StoreUnavailableCause};
use crate::context_db::ContextDb;

pub async fn check(
    params: CheckParams,
    old_store_path: &Path,
    module: Arc<ContextDb>,
) -> Result<CheckReply, Refusal> {
    let source = params.source;
    let mapped = stored_harnesses(&source.harness).ok_or_else(|| {
        Refusal::new(
            "not_found",
            "The source harness is not supported for import.",
            Some(json!({ "harness": source.harness })),
        )
    })?;
    let old_store_path = old_store_path.to_owned();
    tokio::task::spawn_blocking(move || {
        // These numbers only prepare the import, which reads from a checked
        // copy. Walking every page of the old store for one chat's numbers
        // would take minutes on a large one, so read them as the listing does.
        let old = old_store::read_listing(&old_store_path, &module, |conn| {
            read_history(conn, &source.session, mapped)
        })
        .map_err(|old_store::Busy| busy())?;
        let reply = match old {
            OldStoreRead::None => CheckReply {
                ok: true,
                floor: 0,
                summaries: 0,
            },
            OldStoreRead::Plugin {
                value: Ok(reply), ..
            } => reply,
            OldStoreRead::Plugin {
                value: Err(error), ..
            } if is_busy(&error) => return Err(busy()),
            OldStoreRead::Plugin {
                value: Err(error), ..
            } => {
                tracing::warn!(%error, "could not read legacy import history");
                return Err(store_unavailable(StoreUnavailableCause::Unreadable));
            }
            OldStoreRead::Unreadable { cause, .. } => return Err(store_unavailable(cause)),
        };

        // The source is the record's key, not the current request's import id.
        let refusal = module
            .with_connection(|conn| check_record(conn, &source))
            .map_err(|error| {
                if is_busy(&error) {
                    busy()
                } else {
                    internal(error)
                }
            })?;
        match refusal {
            Some(refusal) => Err(refusal),
            None => Ok(reply),
        }
    })
    .await
    .map_err(internal)?
}

fn read_history(conn: &Connection, session: &str, mapped: &[&str]) -> rusqlite::Result<CheckReply> {
    // Tags share a number space across harnesses; summaries belong only to
    // the harnesses whose payload the import will copy.
    let floor: i64 = conn.query_row(
        "SELECT coalesce(max(tag_number), 0) FROM tags WHERE session_id = ?1",
        [session],
        |row| row.get(0),
    )?;
    let mut count = conn.prepare_cached(
        "SELECT count(*) FROM compartments WHERE session_id = ?1 AND harness = ?2",
    )?;
    let summaries = mapped.iter().try_fold(0, |total, harness| {
        count
            .query_row(params![session, harness], |row| row.get::<_, i64>(0))
            .map(|n| total + n as u64)
    })?;
    Ok(CheckReply {
        ok: true,
        floor: floor.max(0) as u64,
        summaries,
    })
}

fn check_record(conn: &Connection, source: &Source) -> rusqlite::Result<Option<Refusal>> {
    let deleted = super::records::chat_deleted();
    conn.query_row(
        &format!(
            "SELECT state, import_id, agent_id, session_ref, {deleted}
             FROM mc_import_records
             WHERE source_harness = ?1 AND source_session = ?2"
        ),
        params![source.harness, source.session],
        |row| {
            let state: String = row.get(0)?;
            match state.as_str() {
                "retired" if row.get(4)? => Ok(None),
                "retired" => Ok(Some(Refusal::new(
                    "chat_retired",
                    "The imported chat was retired.",
                    None,
                ))),
                "done" => {
                    let import_id: String = row.get(1)?;
                    let agent_id: String = row.get(2)?;
                    let session_ref: String = row.get(3)?;
                    Ok(Some(Refusal::new(
                        "already_imported",
                        "The source chat has already been imported.",
                        Some(json!({ "import_id": import_id, "agent_id": agent_id, "session_ref": session_ref })),
                    )))
                }
                _ => Ok(None),
            }
        },
    )
    .optional()
    .map(Option::flatten)
}

fn is_busy(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
}

fn busy() -> Refusal {
    Refusal::new(
        "busy",
        "The import store is busy.",
        Some(json!({ "retry_after_ms": super::service::RETRY_AFTER_MS })),
    )
}

fn store_unavailable(cause: StoreUnavailableCause) -> Refusal {
    Refusal::new(
        "store_unavailable",
        "The legacy import store is unavailable.",
        Some(json!({ "cause": cause })),
    )
}

fn internal(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(%error, "could not read import status");
    Refusal::new("internal", "Could not read import status.", None)
}
