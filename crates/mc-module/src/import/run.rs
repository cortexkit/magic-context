//! Chat import ordering and recovery. The caller supplies the sealed list
//! reader and the first-view builder; neither is called to replay a receipt.

use std::{collections::HashSet, future::Future, path::PathBuf, sync::Arc};

use cortexkit_role_compaction::{view::View, wire::Refusal};
use rusqlite::{params, Connection, OpenFlags};

use super::records::{db_error, internal, target_exists, Record};
use super::wire::{Destination, RunDone, RunParams, WorkReply};
use super::{chat_copy, list::ImportList, positions, records, service, snapshot, tags};
use crate::{
    agent_data::{
        gate::import_holds::{chat_held, ImportClaim, ImportGuard},
        gate::Retired,
        Journal,
    },
    context_db::ContextDb,
    store::{Durable, Store},
};

pub struct RunEngine {
    pub old_store_path: PathBuf,
    pub module: Arc<ContextDb>,
    pub session_store: PathBuf,
    pub journal: Arc<Journal>,
}

pub struct RunList {
    pub list: ImportList,
    /// Only the listing that read the OpenCode store can name this path.
    pub opencode_db: Option<PathBuf>,
}

pub struct ViewInputs<'a> {
    pub request: &'a RunParams,
    pub positions: &'a positions::Positions<'a>,
    pub tags: &'a tags::TagPlan,
    pub queued: &'a HashSet<i64>,
}

pub struct FirstView {
    pub view: View,
    pub durable: Durable,
    pub queued_drops_applied: u64,
}

enum Action {
    Reply(Vec<u8>),
    Finish(Record),
    Copy(Option<Record>),
}

impl RunEngine {
    /// For service replay before starting a task, including when both slots
    /// are in use. A second lookup under the journal lock admits actual work.
    pub async fn load_reply(
        self: &Arc<Self>,
        request: &RunParams,
    ) -> Result<Option<service::StoredReply>, Refusal> {
        let engine = self.clone();
        let request = request.clone();
        tokio::task::spawn_blocking(move || {
            let db = crate::sqlite_checkpoint::open_context(
                &engine.module.path,
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(db_error)?;
            engine.saved_reply(&db, &request)
        })
        .await
        .map_err(internal)?
    }

    pub async fn run<F, Fut, V>(
        self: &Arc<Self>,
        request: RunParams,
        digest: String,
        read_list: F,
        build_view: V,
    ) -> Result<Vec<u8>, Refusal>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<RunList, Refusal>>,
        V: FnOnce(ViewInputs<'_>) -> Result<FirstView, Refusal> + Send + 'static,
    {
        let engine = self.clone();
        let (request, digest, action, hold) = tokio::task::spawn_blocking(move || {
            let db = ContextDb::open_for_move(&engine.module.path).map_err(internal)?;
            let (action, hold) = db.with_connection(|db| engine.admit(db, &request, &digest))?;
            Ok::<_, Refusal>((request, digest, action, hold))
        })
        .await
        .map_err(internal)??;
        match action {
            Action::Reply(bytes) => Ok(bytes),
            Action::Finish(record) => {
                let engine = self.clone();
                tokio::task::spawn_blocking(move || {
                    let hold = hold.expect("finishing import owns its hold");
                    let db = ContextDb::open_for_move(&engine.module.path).map_err(internal)?;
                    let store = Store::open_for_move(&engine.session_store).map_err(internal)?;
                    let reply =
                        db.with_connection(|db| records::complete(db, &store, &record, now_ms()))?;
                    hold.done();
                    if record.import_id != request.import_id {
                        Err(record.already_imported())
                    } else {
                        matching(reply, &digest)
                    }
                })
                .await
                .map_err(internal)?
            }
            Action::Copy(prior) => {
                let hold = hold.expect("import copy owns its hold");
                if super::harness_map::stored_harnesses(&request.source.harness).is_none() {
                    return Err(Refusal::new(
                        "not_found",
                        "The source harness is not supported for import.",
                        Some(serde_json::json!({"harness": request.source.harness})),
                    ));
                }
                let list = read_list().await?;
                let engine = self.clone();
                tokio::task::spawn_blocking(move || {
                    engine.copy(&request, &digest, prior.as_ref(), &list, hold, build_view)
                })
                .await
                .map_err(internal)?
            }
        }
    }

    fn saved_reply(
        &self,
        db: &Connection,
        request: &RunParams,
    ) -> Result<Option<service::StoredReply>, Refusal> {
        let recorded = records::retirement(db, request)?;
        let reply = records::reply(db, request).map_err(db_error)?;
        // A live retire puts up the gate before it writes its first row.
        // Check it after the store reads, before replying or claiming a hold.
        for id in std::iter::once(request.destination.session.as_str()).chain(recorded.as_deref()) {
            match self.journal.gate().retired(id) {
                Some(Retired::Deleting | Retired::Deleted) => return Err(records::chat_retired()),
                Some(Retired::Deciding) => return Err(chat_held()),
                None => {}
            }
        }
        Ok(reply)
    }

    fn admit(
        &self,
        db: &Connection,
        request: &RunParams,
        digest: &str,
    ) -> Result<(Action, Option<ImportGuard>), Refusal> {
        let source = &request.source;
        self.journal.admit_import(
            (source.harness.clone(), source.session.clone()),
            &request.import_id,
            || {
                if let Some(reply) = self.saved_reply(db, request)? {
                    return Ok((Action::Reply(matching(reply, digest)?), None));
                }
                let record = records::find(db, source).map_err(db_error)?;
                let durable = record.as_ref().map(|record| record.target.session.clone());
                let mut requested = request.destination.session.clone();
                let action = match record {
                    Some(record) if record.state == "done" => return Err(record.already_imported()),
                    Some(record) if record.state == "finishing" => {
                        requested.clone_from(&record.target.session);
                        Action::Finish(record)
                    }
                    prior => Action::Copy(prior),
                };
                if records::claimed(db, source, &source.session).map_err(db_error)?
                    || records::claimed(db, source, &requested).map_err(db_error)?
                    || durable
                        .as_ref()
                        .filter(|id| *id != &requested)
                        .map(|id| records::claimed(db, source, id))
                        .transpose()
                        .map_err(db_error)?
                        .unwrap_or(false)
                {
                    return Err(chat_held());
                }
                Ok((action, Some(ImportClaim { durable, requested })))
            },
        )
    }

    fn copy(
        &self,
        request: &RunParams,
        digest: &str,
        prior: Option<&Record>,
        list: &RunList,
        hold: ImportGuard,
        build_view: impl FnOnce(ViewInputs<'_>) -> Result<FirstView, Refusal>,
    ) -> Result<Vec<u8>, Refusal> {
        let context = ContextDb::open_for_move(&self.module.path).map_err(internal)?;
        let store = Store::open_for_move(&self.session_store).map_err(internal)?;
        let mut snapshot =
            snapshot::take(&self.old_store_path, &self.module).map_err(wire_refusal)?;
        let snapshot = snapshot.as_mut().map(snapshot::Snapshot::connection);
        let (positions, snapshot) = match snapshot {
            Some(snapshot) => (
                positions::plan(
                    Some(snapshot),
                    &request.source,
                    &list.list,
                    list.opencode_db.as_deref(),
                ),
                Some(&*snapshot),
            ),
            None => (
                positions::plan(None, &request.source, &list.list, None),
                None,
            ),
        };
        let positions = positions.map_err(wire_refusal)?;
        let tags = tags::build(snapshot, &request.source, &positions, request.floor)
            .map_err(wire_refusal)?;
        let queued = chat_copy::queued_drops(snapshot, &request.source, &tags).map_err(db_error)?;
        let now = now_ms();
        context.with_connection(|db| {
            records::retirement(db, request)?;
            require_vacant(db, &store, &request.destination, prior)?;
            if let Some(record) = prior {
                chat_copy::clear_partial(db, &record.target).map_err(db_error)?;
            }
            records::begin(db, request).map_err(db_error)?;
            hold.recorded();
            chat_copy::copy(db, snapshot, request, &positions, &tags, now).map_err(db_error)
        })?;

        let FirstView {
            view,
            durable,
            queued_drops_applied,
        } = build_view(ViewInputs {
            request,
            positions: &positions,
            tags: &tags,
            queued: &queued,
        })?;
        let cut = positions.cut().map_or(0, |(entry, _)| entry);
        let bytes = service::encode(WorkReply::Done {
            done: RunDone {
                view,
                tag_checkpoint: tags.tag_checkpoint,
                summaries: positions.summaries.len() as u64,
                summaries_left_out: positions.summaries_left_out,
                tail_messages: positions
                    .rows
                    .iter()
                    .filter(|row| row.entry.is_some_and(|entry| entry > cut))
                    .count() as u64,
                queued_drops_applied,
                tags_left_out: tags.tags_left_out,
                tags_unresolved: tags.tags_unresolved,
                alignment_warnings: positions.alignment_warnings,
            },
        });
        context.with_connection(|db| {
            records::finish(db, request, digest, &bytes, durable)?;
            let record = records::find(db, &request.source)
                .map_err(db_error)?
                .ok_or_else(|| internal("The finishing record disappeared."))?;
            records::complete(db, &store, &record, now_ms())
        })?;
        hold.done();
        Ok(bytes)
    }
}

/// The legacy source lives in a different store. Only the unfinished record's
/// exact payload is exempt; any other holder, even in another harness, is an
/// existing destination. No session-store rows are owned by `in_progress`.
fn require_vacant(
    db: &Connection,
    store: &Store,
    dest: &Destination,
    prior: Option<&Record>,
) -> Result<(), Refusal> {
    if !store
        .session_holders(&dest.session)
        .map_err(internal)?
        .is_empty()
    {
        return Err(target_exists());
    }
    let own = prior.filter(|record| record.target.session == dest.session);
    for (table, column, has_harness) in crate::move_in::session_row_tables(db)
        .map_err(internal)?
        .into_iter()
        .chain([("session_agent".into(), "session".into(), true)])
    {
        let partial = own.filter(|_| column == "session_id").and_then(|_| {
            chat_copy::PARTIAL_TABLES
                .iter()
                .find(|(name, _, _)| *name == table)
        });
        let excluded = match partial {
            Some((_, _, "")) if !has_harness => continue,
            Some(("notes", _, _)) => "AND NOT (harness=?2 AND type='session')",
            Some(_) => "AND harness IS NOT ?2",
            None => "AND ?2 IS ?2",
        };
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE {}=?1 {excluded})",
            crate::move_batches::quoted(&table),
            crate::move_batches::quoted(&column)
        );
        if db
            .query_row(
                &sql,
                params![dest.session, own.map(|r| r.target.harness.as_str())],
                |row| row.get::<_, bool>(0),
            )
            .map_err(db_error)?
        {
            return Err(target_exists());
        }
    }
    Ok(())
}

/// Called once before any session can dispatch. Keep each failed record as
/// an orphan: it still owns its rows and must not be served or retargeted.
pub fn recover(
    db: &mut Connection,
    store: Option<&Store>,
    journal: &Journal,
) -> rusqlite::Result<Vec<Refusal>> {
    let mut failures = Vec::new();
    for record in records::unfinished(db)?
        .into_iter()
        .filter(|r| r.state == "finishing")
    {
        let result = if !record.runner_known {
            Err(internal("The finishing record has no destination runner."))
        } else if let Some(store) = store {
            records::complete(db, store, &record, now_ms())
        } else {
            Err(internal("The session store is not open."))
        };
        if let Err(failure) = result {
            failures.push(failure);
        }
    }
    for record in records::unfinished(db)? {
        journal.gate().load_orphan_import(
            (record.source.harness, record.source.session),
            record.target.session,
        );
    }
    Ok(failures)
}

fn matching(reply: service::StoredReply, digest: &str) -> Result<Vec<u8>, Refusal> {
    if reply.digest != digest {
        return Err(service::conflict());
    }
    Ok(reply.bytes)
}

fn wire_refusal(error: super::wire::Refusal) -> Refusal {
    #[derive(serde::Deserialize)]
    struct Fields {
        code: String,
        message: String,
        detail: Option<serde_json::Value>,
    }
    let fields: Fields =
        serde_json::from_value(serde_json::to_value(error).expect("import refusals serialize"))
            .expect("import refusal has code and message");
    Refusal::new(&fields.code, fields.message, fields.detail)
}

fn now_ms() -> i64 {
    crate::retire::now_ms()
}
