//! One module-owned worker, with each step able to start again from the ledger.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::{read::SessionRef, wire::Refusal};
use serde_json::Value;

use crate::agent_data::gate::import_holds::{ImportClaim, ImportGuard};
use crate::client::ClientError;
use crate::context_db::ContextDb;
use crate::import::copies::{Copies, PreparedCopy};
use crate::import::scan::{Feed, ListingPages, MoveListing};
use crate::module::Module;
use crate::store::Store;
use crate::transport::SubcRunnerClient;

use super::personal::{self, Personal};
use super::source::{self, Observed};
use super::state::{self, Move};
use super::units::Key;
use super::unmanaged::{Ensured, Removed, Unmanaged};

pub(super) trait Backend: ListingPages + Unmanaged + Personal + Send + Sync {}
impl<T: ListingPages + Unmanaged + Personal + Send + Sync> Backend for T {}

struct Production(Module<SubcRunnerClient>);

#[async_trait::async_trait]
impl Personal for Production {
    async fn personal(&self, method: &str, params: &Value) -> Result<Vec<u8>, ClientError> {
        self.0
            .runner_client()
            .import_management(personal::RUNNER, method, params)
            .await
    }

    fn hold(
        &self,
        source: (String, String),
        move_id: &str,
        claim: ImportClaim,
    ) -> Result<Option<ImportGuard>, Refusal> {
        self.0
            .with_import_workers(|live| {
                self.0.journal().admit_import(source, move_id, || {
                    if live(&claim) {
                        return Err(Refusal::new(
                            "already_open",
                            "The chat already has a worker.",
                            None,
                        ));
                    }
                    Ok(((), Some(claim)))
                })
            })
            .map(|(_, guard)| guard)
            .map_err(|error| {
                if error.code == "chat_held" {
                    super::busy()
                } else {
                    error
                }
            })
    }

    fn installed(&self, key: &SessionRef) {
        self.0.app_installed(key);
    }

    fn removed(&self, key: &SessionRef) {
        self.0.app_move_removed(key);
    }
}

#[async_trait::async_trait]
impl ListingPages for Production {
    async fn page(&self, feed: Feed, after: Option<&str>, limit: u16) -> Result<Value, Refusal> {
        self.0.runner_client().page(feed, after, limit).await
    }
}

#[async_trait::async_trait]
impl Unmanaged for Production {
    async fn ensure(&self, path: &str) -> Result<Ensured, Refusal> {
        self.0.runner_client().ensure(path).await
    }

    async fn remove(&self, projects: &[String]) -> Result<Removed, Refusal> {
        self.0.runner_client().remove(projects).await
    }
}

pub(crate) struct Engine {
    pub(super) db: Arc<ContextDb>,
    pub(super) background: Arc<crate::personal::Background>,
    pub(super) old: PathBuf,
    pub(super) store: Arc<Store>,
    #[cfg(test)]
    pub(super) settings_paths: super::settings::UserPaths,
    pub(super) admission: std::sync::Mutex<()>,
    pub(super) free_bytes: fn(&std::path::Path) -> std::io::Result<u64>,
    #[cfg(test)]
    pub(super) auto_start: bool,
    backend: Arc<dyn Backend>,
    copies: Copies,
    work: tokio::sync::Mutex<()>,
    copying: std::sync::Mutex<Option<(String, Key)>>,
}

pub(super) async fn blocking<T: Send + 'static>(
    apply: impl FnOnce() -> rusqlite::Result<T> + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(apply)
        .await
        .map_err(super::internal)?
        .map_err(super::database)
}

impl Engine {
    pub(crate) fn for_module(module: Module<SubcRunnerClient>) -> Option<Arc<Self>> {
        let db = module.import_context()?;
        let store = module.app_move_store()?;
        let old = crate::storage_paths::old_context_db_path().ok()?;
        db.with_connection(|conn| {
            if let Some(id) = state::open_id(conn)? {
                for unit in super::units::chat_targets(conn, &id)? {
                    if let Some(target) = unit
                        .target
                        .filter(|target| unit.state == "copying" && target != &unit.key.source)
                    {
                        module
                            .journal()
                            .gate()
                            .load_orphan_import(super::chats::hold_name(&unit.key), target);
                    }
                }
            }
            Ok::<_, rusqlite::Error>(())
        })
        .map_err(super::database)
        .ok()?;
        let background = module.personal_background();
        let mut engine = Self::new(db, store, old, Arc::new(Production(module)));
        engine.background = background;
        Some(Arc::new(engine))
    }

    pub(super) fn new(
        db: Arc<ContextDb>,
        store: Arc<Store>,
        old: PathBuf,
        backend: Arc<dyn Backend>,
    ) -> Self {
        let background =
            Arc::new(db.with_connection(|conn| crate::personal::Background::load(conn)));
        Self {
            db,
            background,
            store,
            old,
            #[cfg(test)]
            settings_paths: super::settings::UserPaths::default(),
            admission: Default::default(),
            free_bytes: crate::restore::available_disk_bytes,
            #[cfg(test)]
            auto_start: true,
            backend,
            copies: Default::default(),
            work: Default::default(),
            copying: Default::default(),
        }
    }

    pub(super) fn kick(self: &Arc<Self>) {
        #[cfg(test)]
        if !self.auto_start {
            return;
        }
        let engine = self.clone();
        tokio::spawn(async move { engine.resume().await });
    }

    pub(crate) async fn resume(&self) {
        let _worker = self.work.lock().await;
        let mut prepared: Option<(Observed, Arc<PreparedCopy>)> = None;
        let path = self.db.path.clone();
        let mut span: Option<(String, String, Instant)> = None;
        loop {
            let record = retry(|| {
                let path = path.clone();
                blocking(move || {
                    let conn = state::read(&path)?;
                    let Some(id) = state::open_id(&conn)? else {
                        return Ok(None);
                    };
                    Ok(state::load(&conn, &id)?.filter(|m| m.state() == "running"))
                })
            })
            .await;
            let record = match record {
                Ok(Some(record)) => record,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(code=%error.code, "ck-mc: could not read offline move progress");
                    break;
                }
            };
            if span
                .as_ref()
                .is_none_or(|(id, step, _)| id != &record.id || step != &record.step)
            {
                log_end(span.take());
                tracing::info!(move_id=%record.id, step=%record.step, "ck-mc: app move step started");
                span = Some((record.id.clone(), record.step.clone(), Instant::now()));
            }
            let result = if record.step == "removing" {
                retry(|| self.give_up(&record)).await
            } else {
                self.advance(&record, &mut prepared).await
            };
            if let Err(error) = result {
                tracing::info!(move_id=%record.id, step=%record.step, code=%error.code, "ck-mc: app move stopped");
                if retry(|| {
                    let (path, id, step, error) = (
                        path.clone(),
                        record.id.clone(),
                        record.step.clone(),
                        super::wire::Problem {
                            code: error.code.clone(),
                            message: error.message.clone(),
                            detail: error.detail.clone(),
                        },
                    );
                    blocking(move || state::fail(&path, &id, &step, error))
                })
                .await
                .is_err()
                {
                    break;
                }
            }
        }
        log_end(span);
    }

    async fn capture(&self) -> Result<(Observed, Arc<PreparedCopy>), Refusal> {
        let (old, db, copies) = (self.old.clone(), self.db.clone(), self.copies.clone());
        let free = self.free_bytes;
        tokio::task::spawn_blocking(move || {
            let found = source::probe(&old, &db, free)?;
            let copy = copies
                .take_current("offline-move", &old, &db)
                .map_err(|error| {
                    use crate::import::wire::{Refusal as CopyError, StoreUnavailableCause};
                    match error {
                        CopyError::Busy { .. } => super::busy(),
                        CopyError::StoreUnavailable { detail, .. }
                            if matches!(
                                detail.cause,
                                StoreUnavailableCause::Unreadable
                                    | StoreUnavailableCause::MigrationFailed
                            ) =>
                        {
                            source::damaged()
                        }
                        other => super::internal(format_args!("private copy failed: {other:?}")),
                    }
                })?
                .ok_or_else(source::no_old_store)?;
            if source::fingerprint(&old)? != found.fingerprint {
                return Err(super::busy());
            }
            Ok((found, Arc::new(copy)))
        })
        .await
        .map_err(super::internal)?
    }

    pub(super) async fn advance(
        &self,
        record: &Move,
        prepared: &mut Option<(Observed, Arc<PreparedCopy>)>,
    ) -> Result<(), Refusal> {
        let path = &self.db.path;
        if record.step == "copying_store"
            || prepared
                .as_ref()
                .is_none_or(|(seen, _)| seen.fingerprint != record.old.fingerprint)
        {
            // Release the worker's previous lease before checking disk space.
            *prepared = None;
            let latest = retry(|| async {
                if self.still_step(record).await? {
                    self.capture().await.map(Some)
                } else {
                    Ok(None)
                }
            })
            .await?;
            let Some(latest) = latest else {
                return Ok(());
            };
            if record.step == "copying_store" || latest.0.fingerprint != record.old.fingerprint {
                let (path, id, step) = (path.clone(), record.id.clone(), record.step.clone());
                let seen = Observed {
                    schema: latest.0.schema,
                    fingerprint: latest.0.fingerprint.clone(),
                };
                retry(|| {
                    let (path, id, step) = (path.clone(), id.clone(), step.clone());
                    let seen = Observed {
                        schema: seen.schema,
                        fingerprint: seen.fingerprint.clone(),
                    };
                    blocking(move || state::update_source(&path, &id, &seen, &step))
                })
                .await?;
                *prepared = Some(latest);
                return Ok(());
            }
            *prepared = Some(latest);
        }
        let snapshot = &prepared.as_ref().expect("copy is ready before listing").1;
        match record.step.as_str() {
            "listing" => {
                let feeds = super::listing::feeds(&record.apps);
                let listed = retry(|| async {
                    if self.still_step(record).await? {
                        MoveListing::fetch(self.backend.as_ref(), &feeds)
                            .await
                            .map(Some)
                    } else {
                        Ok(None)
                    }
                })
                .await?;
                let Some(listed) = listed else {
                    return Ok(());
                };
                #[cfg(test)]
                let trust_listed_folders = self.backend.trust_listed_folders();
                let (path, id, snapshot) = (path.clone(), record.id.clone(), snapshot.clone());
                let planned = blocking(move || {
                    super::listing::plan(
                        &snapshot.open().map_err(copy_read_error)?,
                        &listed,
                        #[cfg(test)]
                        trust_listed_folders,
                    )
                })
                .await?;
                let planned = Arc::new(planned);
                retry(|| {
                    let (path, id, planned) = (path.clone(), id.clone(), planned.clone());
                    blocking(move || {
                        let record = state::load(&state::read(&path)?, &id)?
                            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                        if record.step != "listing" {
                            return Ok(());
                        }
                        super::listing::reconcile(&path, &record, planned.as_ref().clone())
                    })
                })
                .await
            }
            "projects" => {
                retry(|| async {
                    if !self.still_step(record).await? {
                        return Ok(());
                    }
                    let (lookup, id) = (path.clone(), record.id.clone());
                    let next =
                        blocking(move || super::units::next_project(&state::read(&lookup)?, &id))
                            .await?;
                    if let Some(unit) = next {
                        let identity = (record.id.clone(), unit.key.clone());
                        let started_here = self.copying.lock().expect("copying project").as_ref()
                            == Some(&identity);
                        if unit.state == "copying" && !started_here {
                            let (path, id, key) =
                                (path.clone(), identity.0.clone(), identity.1.clone());
                            blocking(move || super::cleanup::remove_scope(&path, &id, Some(&key)))
                                .await?;
                        }
                        // Within this process the snapshot and completed
                        // batches are still usable after a busy writer.
                        *self.copying.lock().expect("copying project") = Some(identity);
                        let result = super::projects::copy(
                            &self.db,
                            &record.id,
                            unit,
                            snapshot.clone(),
                            self.backend.as_ref(),
                        )
                        .await;
                        if result.is_ok() {
                            self.copying.lock().expect("copying project").take();
                        }
                        result
                    } else {
                        self.step(record, "chats").await
                    }
                })
                .await
            }
            "chats" => {
                retry(|| async {
                    if !self.still_step(record).await? {
                        return Ok(());
                    }
                    let (lookup, id) = (path.clone(), record.id.clone());
                    let next =
                        blocking(move || super::units::next_chat(&state::read(&lookup)?, &id))
                            .await?;
                    if let Some(unit) = next {
                        super::chats::copy(
                            path,
                            self.store.clone(),
                            &record.id,
                            unit,
                            snapshot.clone(),
                            self.backend.clone(),
                        )
                        .await
                    } else {
                        self.step(record, "checking").await
                    }
                })
                .await
            }
            "checking" => {
                retry(|| {
                    let (path, id, snapshot) = (path.clone(), record.id.clone(), snapshot.clone());
                    blocking(move || {
                        let record = state::load(&state::read(&path)?, &id)?
                            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                        if record.step != "checking" {
                            return Ok(());
                        }
                        super::account::check(
                            &snapshot.open().map_err(copy_read_error)?,
                            &path,
                            record,
                        )
                    })
                })
                .await
            }
            _ => Err(super::internal("unknown move step")),
        }
    }

    async fn step(&self, record: &Move, to: &'static str) -> Result<(), Refusal> {
        let (path, id, from) = (self.db.path.clone(), record.id.clone(), record.step.clone());
        blocking(move || state::step(&path, &id, &from, to))
            .await
            .map(|_| ())
    }

    async fn still_step(&self, record: &Move) -> Result<bool, Refusal> {
        let (path, id, step) = (self.db.path.clone(), record.id.clone(), record.step.clone());
        blocking(move || {
            Ok(state::load(&state::read(&path)?, &id)?
                .is_some_and(|record| record.state() == "running" && record.step == step))
        })
        .await
    }

    async fn give_up(&self, record: &Move) -> Result<(), Refusal> {
        let opened = super::chats::give_up(
            &self.db.path,
            &record.id,
            self.store.clone(),
            self.backend.as_ref(),
        )
        .await?;
        let (path, id) = (self.db.path.clone(), record.id.clone());
        let totals = blocking(move || {
            super::cleanup::remove_scope(&path, &id, None)?;
            Ok(state::load(&state::read(&path)?, &id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?
                .totals)
        })
        .await?;
        let created: Vec<_> = totals
            .created
            .difference(&totals.removal_checked)
            .cloned()
            .collect();
        for batch in created.chunks(crate::legacy_projects::IMPORT_BATCH) {
            let (path, id, batch) = (self.db.path.clone(), record.id.clone(), batch.to_vec());
            let empty =
                blocking(move || super::cleanup::empty_projects(&path, &id, &batch)).await?;
            if empty.is_empty() {
                continue;
            }
            let reply = self.backend.remove(&empty).await?;
            reply.check(&empty)?;
            for entry in reply
                .kept
                .iter()
                .filter(|entry| entry.reason != "not_found")
            {
                tracing::debug!(project_id=%entry.project_id, reason=%entry.reason, "ck-mc: kept project after app move");
            }
            let (path, id) = (self.db.path.clone(), record.id.clone());
            blocking(move || super::cleanup::record_projects(&path, &id, reply)).await?;
        }
        let (path, id) = (self.db.path.clone(), record.id.clone());
        blocking(move || {
            let totals = state::load(&state::read(&path)?, &id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?.totals;
            let kept: u64 = totals.left.iter().filter(|line| line.kind == "project").map(|line| line.count).sum();
            tracing::info!(move_id=%id, kept, unknown=totals.creation_unknown.len(), "ck-mc: app move project cleanup checked");
            let mut totals = state::Totals { left: totals.left, ..Default::default() };
            if opened > 0 {
                totals.left.push(super::wire::Left { kind: "chat".into(), reason: "opened".into(), count: opened });
            }
            state::finish(&path, &id, "removing", "given_up", &totals, None)
        }).await
    }
}

fn log_end(step: Option<(String, String, Instant)>) {
    if let Some((id, step, started)) = step {
        tracing::info!(move_id=%id, %step, elapsed_ms=started.elapsed().as_millis(), "ck-mc: app move step ended");
    }
}

fn copy_read_error(error: crate::import::wire::Refusal) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(format!(
        "private copy: {error:?}"
    ))))
}

async fn retry<T, F: Future<Output = Result<T, Refusal>>>(
    mut work: impl FnMut() -> F,
) -> Result<T, Refusal> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let mut pause = Duration::from_millis(100);
    loop {
        match work().await {
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "busy" | "not_ready" | "service_unavailable"
                ) && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(
                    pause.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
                )
                .await;
                pause = (pause * 2).min(Duration::from_secs(10));
            }
            result => return result,
        }
    }
}
