//! Chat import ordering and recovery. The caller supplies the sealed list
//! reader and the first-view builder; neither is called to replay a receipt.

use std::{collections::HashSet, future::Future, path::PathBuf, sync::Arc};

use cortexkit_role_compaction::{view::View, wire::Refusal};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use super::records::{db_error, internal, target_exists, Record};
use super::service::WriteFailure;
use super::wire::{Destination, RunDone, RunParams, WorkReply};
use super::{
    chat_copy,
    copies::{Copies, PreparedCopy},
    list::ImportList,
    positions, records, service, tags,
};
use crate::{
    agent_data::{
        gate::import_holds::{chat_held, ImportClaim, ImportGuard},
        gate::Retired,
        Journal,
    },
    client::RunnerClient,
    context_db::ContextDb,
    module::Module,
    routing::Router,
    store::{Durable, Store},
    transport::SubcRunnerClient,
};

pub struct RunEngine {
    pub old_store_path: PathBuf,
    pub module: Arc<ContextDb>,
    pub session_store: PathBuf,
    pub journal: Arc<Journal>,
    /// Shared with every other operation of the running module.
    pub copies: Copies,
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
    pub(crate) legacy_usage: LegacyUsage,
}

#[derive(Default)]
pub(crate) struct LegacyUsage {
    pub model: Option<String>,
    pub usable: Option<u64>,
}

impl LegacyUsage {
    pub(super) fn read(
        db: Option<&Connection>,
        source: &super::wire::Source,
    ) -> rusqlite::Result<Self> {
        let Some(db) = db else {
            return Ok(Self::default());
        };
        let Some((harness, model, limit)) = db.query_row(
            "SELECT harness, last_observed_model_key, last_usage_context_limit FROM session_meta WHERE session_id=?1",
            [&source.session],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, i64>(2)?)),
        ).optional()? else { return Ok(Self::default()) };
        if !super::harness_map::stored_harnesses(&source.harness)
            .is_some_and(|mapped| mapped.contains(&harness.as_str()))
        {
            return Ok(Self::default());
        }
        Ok(Self {
            model,
            usable: u64::try_from(limit).ok().filter(|limit| *limit != 0),
        })
    }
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
        self.load_reply_with_step(request)
            .await
            .map_err(WriteFailure::into_refusal)
    }

    pub(super) async fn load_reply_with_step(
        self: &Arc<Self>,
        request: &RunParams,
    ) -> Result<Option<service::StoredReply>, WriteFailure> {
        let engine = self.clone();
        let request = request.clone();
        tokio::task::spawn_blocking(move || {
            let db = crate::sqlite_checkpoint::open_context(
                &engine.module.path,
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(db_error)
            .map_err(WriteFailure::at("records"))?;
            engine.saved_reply(&db, &request)
        })
        .await
        .map_err(internal)
        .map_err(WriteFailure::at("records"))?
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
        self.run_guarded::<SubcRunnerClient, _, _, _>(None, request, digest, read_list, build_view)
            .await
    }

    pub(crate) async fn run_guarded<C, F, Fut, V>(
        self: &Arc<Self>,
        module: Option<Module<C>>,
        request: RunParams,
        digest: String,
        read_list: F,
        build_view: V,
    ) -> Result<Vec<u8>, Refusal>
    where
        C: RunnerClient + Router + Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<RunList, Refusal>>,
        V: FnOnce(ViewInputs<'_>) -> Result<FirstView, Refusal> + Send + 'static,
    {
        self.run_guarded_with_step(module, request, digest, read_list, build_view)
            .await
            .map_err(WriteFailure::into_refusal)
    }

    pub(super) async fn run_guarded_with_step<C, F, Fut, V>(
        self: &Arc<Self>,
        module: Option<Module<C>>,
        request: RunParams,
        digest: String,
        read_list: F,
        build_view: V,
    ) -> Result<Vec<u8>, WriteFailure>
    where
        C: RunnerClient + Router + Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<RunList, Refusal>>,
        V: FnOnce(ViewInputs<'_>) -> Result<FirstView, Refusal> + Send + 'static,
    {
        // Told once the chat's rows are in place, so the app reads know it
        // before its first Setup.
        let installed = module.clone().map(|module| {
            let destination = &request.destination;
            let key = cortexkit_role_compaction::read::SessionRef::new(
                &destination.runner,
                &destination.harness,
                &destination.session,
            );
            (module, key)
        });
        let result = self
            .run_admitted(module, request, digest, read_list, build_view)
            .await;
        if let (Ok(_), Some((module, key))) = (&result, &installed) {
            module.app_installed(key);
        }
        result
    }

    async fn run_admitted<C, F, Fut, V>(
        self: &Arc<Self>,
        module: Option<Module<C>>,
        request: RunParams,
        digest: String,
        read_list: F,
        build_view: V,
    ) -> Result<Vec<u8>, WriteFailure>
    where
        C: RunnerClient + Router + Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<RunList, Refusal>>,
        V: FnOnce(ViewInputs<'_>) -> Result<FirstView, Refusal> + Send + 'static,
    {
        let engine = self.clone();
        let (request, digest, action, hold) = tokio::task::spawn_blocking(move || {
            let db = ContextDb::open_for_move(&engine.module.path)
                .map_err(internal)
                .map_err(WriteFailure::at("records"))?;
            let admit = |live: &dyn Fn(&ImportClaim) -> bool| {
                db.with_connection(|db| engine.admit(db, &request, &digest, live))
            };
            let (action, hold) = match module {
                Some(module) => module.with_import_workers(admit),
                None => admit(&|_| false),
            }
            .map_err(|refusal| {
                let step = if refusal.code == "chat_retired" {
                    "retirement"
                } else {
                    "admission"
                };
                WriteFailure::at(step)(refusal)
            })?;
            Ok::<_, WriteFailure>((request, digest, action, hold))
        })
        .await
        .map_err(internal)
        .map_err(WriteFailure::at("admission"))??;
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
                .map_err(internal)
                .and_then(|result| result)
                .map_err(WriteFailure::at("records"))
            }
            Action::Copy(prior) => {
                let hold = hold.expect("import copy owns its hold");
                if super::harness_map::stored_harnesses(&request.source.harness).is_none() {
                    return Err(WriteFailure::at("list")(Refusal::new(
                        "not_found",
                        "The source harness is not supported for import.",
                        Some(serde_json::json!({"harness": request.source.harness})),
                    )));
                }
                let list = read_list().await.map_err(WriteFailure::at("list"))?;
                let engine = self.clone();
                tokio::task::spawn_blocking(move || {
                    engine.copy(&request, &digest, prior.as_ref(), &list, hold, build_view)
                })
                .await
                .map_err(internal)
                .map_err(WriteFailure::at("copy"))?
            }
        }
    }

    fn saved_reply(
        &self,
        db: &Connection,
        request: &RunParams,
    ) -> Result<Option<service::StoredReply>, WriteFailure> {
        let recorded = records::retirement(db, request).map_err(WriteFailure::at("retirement"))?;
        let reply = records::reply(db, request)
            .map_err(db_error)
            .map_err(WriteFailure::at("records"))?;
        // A live retire puts up the gate before it writes its first row.
        // Check it after the store reads, before replying or claiming a hold.
        for id in std::iter::once(request.destination.session.as_str()).chain(recorded.as_deref()) {
            match self.journal.gate().retired(id) {
                Some(Retired::Deleting | Retired::Deleted) => {
                    return Err(WriteFailure::at("retirement")(records::chat_retired()))
                }
                Some(Retired::Deciding | Retired::Erasing) => {
                    return Err(WriteFailure::at("retirement")(chat_held()))
                }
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
        live: &dyn Fn(&ImportClaim) -> bool,
    ) -> Result<(Action, Option<ImportGuard>), Refusal> {
        let source = &request.source;
        self.journal.admit_import(
            (source.harness.clone(), source.session.clone()),
            &request.import_id,
            || {
                if let Some(reply) = self
                    .saved_reply(db, request)
                    .map_err(WriteFailure::into_refusal)?
                {
                    return Ok((Action::Reply(matching(reply, digest)?), None));
                }
                // `saved_reply` let a tombstone pass only when its chat is
                // deleted to the end: then this is a first import again.
                let record = records::find(db, source)
                    .map_err(db_error)?
                    .filter(|record| record.state != "retired");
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
                let claim = ImportClaim { durable, requested };
                if live(&claim) {
                    return Err(Refusal::new(
                        "not_ready",
                        "A destination worker is still running; retry after it ends.",
                        None,
                    ));
                }
                Ok((action, Some(claim)))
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
    ) -> Result<Vec<u8>, WriteFailure> {
        let context = ContextDb::open_for_move(&self.module.path)
            .map_err(internal)
            .map_err(WriteFailure::at("records"))?;
        #[cfg(feature = "context-db-timing")]
        context
            .with_connection(|db| super::timing::attach(db, &context.path))
            .map_err(db_error)
            .map_err(WriteFailure::at("records"))?;
        let store = Store::open_for_move(&self.session_store)
            .map_err(internal)
            .map_err(WriteFailure::at("records"))?;
        let prepared = self
            .copies
            .take(&request.import_id, &self.old_store_path, &self.module)
            .map_err(wire_refusal)
            .map_err(WriteFailure::at("snapshot"))?;
        let snapshot = prepared
            .as_ref()
            .map(PreparedCopy::open)
            .transpose()
            .map_err(wire_refusal)
            .map_err(WriteFailure::at("snapshot"))?;
        let snapshot = snapshot.as_ref();
        let positions = positions::plan(
            snapshot,
            &request.source,
            &list.list,
            list.opencode_db.as_deref(),
        )
        .map_err(wire_refusal)
        .map_err(WriteFailure::at("positions"))?;
        let mut tags = tags::build(snapshot, &request.source, &positions, request.floor)
            .map_err(wire_refusal)
            .map_err(WriteFailure::at("tags"))?;
        let queued = chat_copy::queued_drops(snapshot, &request.source, &tags)
            .map_err(db_error)
            .map_err(WriteFailure::at("queued_drops"))?;
        tags.leave_unaddressable_drops(&positions, &queued);
        let legacy_usage = LegacyUsage::read(snapshot, &request.source)
            .map_err(db_error)
            .map_err(WriteFailure::at("legacy_usage"))?;
        let now = now_ms();
        context.with_connection(|db| {
            records::retirement(db, request).map_err(WriteFailure::at("retirement"))?;
            require_vacant(
                db,
                &store,
                &request.destination,
                prior.map(|record| &record.target),
            )
            .map_err(WriteFailure::at("vacancy"))?;
            if let Some(record) = prior {
                chat_copy::clear_partial(db, &record.target)
                    .map_err(db_error)
                    .map_err(WriteFailure::at("copy"))?;
            }
            records::begin(db, request)
                .map_err(db_error)
                .map_err(WriteFailure::at("records"))?;
            hold.recorded();
            chat_copy::copy(db, snapshot, request, &positions, &tags, now)
                .map_err(db_error)
                .map_err(WriteFailure::at("copy"))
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
            legacy_usage,
        })
        .map_err(WriteFailure::at("view"))?;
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
        context
            .with_connection(|db| {
                records::finish(db, request, digest, &bytes, durable)?;
                let record = records::find(db, &request.source)
                    .map_err(db_error)?
                    .ok_or_else(|| internal("The finishing record disappeared."))?;
                records::complete(db, &store, &record, now_ms())
            })
            .map_err(WriteFailure::at("records"))?;
        hold.done();
        Ok(bytes)
    }
}

/// The legacy source lives in a different store. Only the unfinished record's
/// exact payload is exempt; any other holder, even in another harness, is an
/// existing destination. No session-store rows are owned by `in_progress`.
pub(crate) fn require_vacant(
    db: &Connection,
    store: &Store,
    dest: &Destination,
    prior: Option<&Destination>,
) -> Result<(), Refusal> {
    if !store
        .session_holders(&dest.session)
        .map_err(internal)?
        .is_empty()
    {
        return Err(target_exists());
    }
    // An id that keeps the rows of a chat that switched harness is taken even
    // when no row of a table this check reads carries it now.
    if crate::storage_name::storage_of(db, &dest.harness, &dest.session)
        .map_err(db_error)?
        .is_none_or(|name| name.session() != dest.session)
    {
        return Err(target_exists());
    }
    let own = prior.filter(|target| target.session == dest.session);
    for (table, column, has_harness) in crate::move_in::session_row_tables(db)
        .map_err(internal)?
        .into_iter()
        .chain([("session_agent".into(), "session".into(), true)])
    {
        // `source_session_id` only records which chat a row came from, such as
        // a memory saved from this chat. The project step of the same import
        // copies those memories before the history step runs, so they don't
        // mean another chat already lives at the destination.
        if column == "source_session_id" {
            continue;
        }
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
        if table == "message_history_fts" {
            if crate::move_batches::message_rows_exist(
                db,
                &crate::storage_name::StorageId::own(&dest.session),
            )
            .map_err(db_error)?
            {
                return Err(target_exists());
            }
            continue;
        }
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE {}=?1 {excluded})",
            crate::move_batches::quoted(&table),
            crate::move_batches::quoted(&column)
        );
        if db
            .query_row(
                &sql,
                params![dest.session, own.map(|target| target.harness.as_str())],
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

pub(crate) fn wire_refusal(error: super::wire::Refusal) -> Refusal {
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
