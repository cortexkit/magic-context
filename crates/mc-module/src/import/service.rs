//! Admission, request dispatch and replay for the local legacy import service.

use super::wire::{
    CheckParams, CheckReply, ProjectDone, ProjectParams, ProjectsReply, Reply, Request, RunParams,
    RunningState, ScanParams, ScanReply, WorkReply,
};
use super::{IMPORT_PROJECT, IMPORT_RUN};
use cortexkit_role_compaction::wire::Refusal;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;
use tokio::time::Instant;

pub const WAIT: Duration = Duration::from_secs(5);
pub const MAX_READING: usize = 2;
pub const RETRY_AFTER_MS: u64 = 2_000;
const OUTCOME_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy)]
pub enum Caller {
    Prefrontal,
    Desktop,
}

/// A durable reply is keyed by the operation, import id, and project or source.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ReplyKey {
    pub op: &'static str,
    pub import_id: String,
    /// Project id for project, source harness for run.
    pub scope: String,
    /// Empty for project, source session for run.
    pub session: String,
}

#[derive(Clone)]
pub enum WriteRequest {
    Project(ProjectParams),
    Run(Box<RunParams>),
}

impl WriteRequest {
    fn key(&self) -> ReplyKey {
        match self {
            Self::Project(params) => ReplyKey {
                op: IMPORT_PROJECT,
                import_id: params.import_id.clone(),
                scope: params.project_id.clone(),
                session: String::new(),
            },
            Self::Run(params) => ReplyKey {
                op: IMPORT_RUN,
                import_id: params.import_id.clone(),
                scope: params.source.harness.clone(),
                session: params.source.session.clone(),
            },
        }
    }

    fn digest(&self) -> String {
        // Hash typed data, not the incoming bytes: JSON formatting and member
        // order do not make a different request.
        let body = match self {
            Self::Project(params) => serde_json::to_vec(&(IMPORT_PROJECT, params)),
            Self::Run(params) => serde_json::to_vec(&(IMPORT_RUN, params)),
        }
        .expect("import params serialize");
        format!("{:x}", Sha256::digest(body))
    }
}

pub struct StoredReply {
    pub digest: String,
    /// The complete successful frame body. A replay sends it as-is.
    pub bytes: Vec<u8>,
}

/// Store and operation boundary. Each operation opens its own connections.
/// Until an implementation is installed, the declared service fails closed.
#[async_trait::async_trait]
pub trait Backend: Send + Sync + 'static {
    async fn scan(&self, params: ScanParams) -> Result<ScanReply, Refusal>;
    async fn projects(&self) -> Result<ProjectsReply, Refusal>;
    async fn check(&self, params: CheckParams) -> Result<CheckReply, Refusal>;

    /// A read-only lookup in the module store. For run, retirement must be
    /// checked before handing out a receipt, even when a receipt exists.
    async fn load_reply(
        &self,
        request: &WriteRequest,
        key: &ReplyKey,
    ) -> Result<Option<StoredReply>, Refusal>;

    async fn project(&self, params: &ProjectParams) -> Result<ProjectDone, Refusal>;

    /// Run finalizes its own record and stores its exact frame in one
    /// transaction. The service sends those bytes without re-encoding them.
    async fn run(&self, params: &RunParams, digest: &str) -> Result<Vec<u8>, Refusal>;

    /// Persist only a completed project operation.
    async fn store_project_reply(&self, key: &ReplyKey, reply: &StoredReply)
        -> Result<(), Refusal>;

    #[doc(hidden)]
    async fn load_reply_with_step(
        &self,
        request: &WriteRequest,
        key: &ReplyKey,
    ) -> Result<Option<StoredReply>, WriteFailure> {
        self.load_reply(request, key)
            .await
            .map_err(WriteFailure::at("records"))
    }

    #[doc(hidden)]
    async fn run_with_step(
        &self,
        params: &RunParams,
        digest: &str,
    ) -> Result<Vec<u8>, WriteFailure> {
        self.run(params, digest).await.map_err(WriteFailure::from)
    }
}

#[doc(hidden)]
pub struct WriteFailure {
    step: Option<&'static str>,
    refusal: Refusal,
}

impl WriteFailure {
    pub(super) fn at(step: &'static str) -> impl FnOnce(Refusal) -> Self {
        move |refusal| Self {
            step: Some(step),
            refusal,
        }
    }

    pub(super) fn into_refusal(self) -> Refusal {
        self.refusal
    }
}

impl From<Refusal> for WriteFailure {
    fn from(refusal: Refusal) -> Self {
        Self {
            step: None,
            refusal,
        }
    }
}

type Outcome = Result<Vec<u8>, Refusal>;
type Receiver = watch::Receiver<Option<Arc<Outcome>>>;
type SharedWork = Arc<Mutex<Work>>;

#[derive(Default)]
struct Work {
    active: HashMap<ReplyKey, Pending>,
    kept: HashMap<ReplyKey, Kept>,
}

struct Pending {
    digest: String,
    answer: watch::Sender<Option<Arc<Outcome>>>,
}

struct Kept {
    digest: String,
    outcome: Arc<Outcome>,
    expires: Instant,
    timer: tokio::task::JoinHandle<()>,
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.timer.abort();
    }
}

enum Admission {
    Attach(Receiver),
    Start(Worker, Receiver),
    Kept(Arc<Outcome>),
    Saved(Vec<u8>),
    Busy,
}

/// Owns the key until the task settles, including if the task stops early.
struct Worker {
    work: Option<SharedWork>,
    key: ReplyKey,
    digest: String,
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(work) = &self.work {
            work.lock().expect("import work").active.remove(&self.key);
        }
    }
}

#[derive(Default)]
pub struct Service {
    backend: Option<Arc<dyn Backend>>,
    work: SharedWork,
}

impl Service {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self {
            backend: Some(backend),
            ..Self::default()
        }
    }

    pub async fn handle(&self, caller: Caller, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        let request = Request::decode(body).map_err(|refusal| {
            #[derive(serde::Deserialize)]
            struct Method<'a> {
                method: &'a str,
            }
            if let Ok(Method {
                method: op @ (IMPORT_PROJECT | IMPORT_RUN),
            }) = serde_json::from_slice::<Method<'_>>(body)
            {
                return log_refusal(op, None, WriteFailure::at("decode")(refusal));
            }
            refusal
        })?;
        let request = match request {
            Request::Scan(params) => return Ok(encode(self.backend()?.scan(params).await?)),
            Request::Projects(_) => return Ok(encode(self.backend()?.projects().await?)),
            Request::Check(params) => {
                require_prefrontal(caller)?;
                return Ok(encode(self.backend()?.check(params).await?));
            }
            Request::Project(params) => WriteRequest::Project(params),
            Request::Run(params) => WriteRequest::Run(Box::new(params)),
        };
        let key = request.key();
        match self.handle_write(caller, &key, &request).await {
            Ok(outcome) => outcome,
            Err(failure) => Err(log_refusal(key.op, Some(&request), failure)),
        }
    }

    fn backend(&self) -> Result<&Arc<dyn Backend>, Refusal> {
        self.backend.as_ref().ok_or_else(|| {
            Refusal::new(
                "store_unavailable",
                "Import is not available in this build.",
                Some(json!({"cause": "unreadable"})),
            )
        })
    }

    async fn handle_write(
        &self,
        caller: Caller,
        key: &ReplyKey,
        request: &WriteRequest,
    ) -> Result<Outcome, WriteFailure> {
        require_prefrontal(caller)?;
        let backend = self.backend()?;
        let digest = request.digest();
        let deadline = Instant::now() + WAIT;
        // Check retirement before any run reply, including a kept outcome.
        let saved = if matches!(request, WriteRequest::Run(_)) {
            tokio::time::timeout_at(deadline, replay(backend.as_ref(), request, key, &digest))
                .await
                .map_err(|_| busy())??
        } else {
            None
        };
        let mut answer = match self.admit(key, &digest, saved)? {
            Admission::Attach(answer) => answer,
            Admission::Start(worker, answer) => {
                let backend = Arc::clone(backend);
                let request = request.clone();
                tokio::spawn(async move {
                    let result = finish(backend.as_ref(), &worker, &request)
                        .await
                        .map_err(|failure| log_refusal(worker.key.op, Some(&request), failure));
                    worker.settle(result);
                });
                answer
            }
            Admission::Kept(outcome) => {
                tracing::info!(op = key.op, import_id = %key.import_id, "ck-mc: delivered kept import outcome");
                return Ok(Arc::unwrap_or_clone(outcome));
            }
            Admission::Saved(bytes) => return Ok(Ok(bytes)),
            Admission::Busy => {
                // A stored answer does not start work or need a slot.
                let saved = match request {
                    WriteRequest::Project(_) => {
                        tokio::time::timeout_at(
                            deadline,
                            replay(backend.as_ref(), request, key, &digest),
                        )
                        .await
                    }
                    WriteRequest::Run(_) => Ok(Ok(None)),
                };
                if let Ok(saved) = saved {
                    if let Some(bytes) = saved? {
                        return Ok(Ok(bytes));
                    }
                }
                return Err(busy().into());
            }
        };
        let completed = tokio::time::timeout_at(deadline, answer.wait_for(Option::is_some)).await;
        match completed {
            Ok(Ok(outcome)) => {
                let received = Arc::clone(outcome.as_ref().expect("waited for an outcome"));
                drop(outcome);
                let mut work = self.work.lock().expect("import work");
                if work
                    .kept
                    .get(key)
                    .is_some_and(|kept| Arc::ptr_eq(&kept.outcome, &received))
                {
                    work.kept.remove(key);
                }
                drop(work);
                Ok(received.as_ref().clone())
            }
            Ok(Err(_)) => Err(Refusal::new(
                "internal",
                "The import stopped without an answer; send the same request again.",
                None,
            )
            .into()),
            Err(_) => Ok(Ok(encode(WorkReply::<()>::Running {
                state: RunningState::Running,
                retry_after_ms: RETRY_AFTER_MS,
            }))),
        }
    }

    fn admit(
        &self,
        key: &ReplyKey,
        digest: &str,
        saved: Option<Vec<u8>>,
    ) -> Result<Admission, Refusal> {
        let mut work = self.work.lock().expect("import work");
        if let Some(kept) = work.kept.get(key) {
            if kept.expires <= Instant::now() {
                work.kept.remove(key);
            } else if kept.digest != digest {
                return Err(conflict());
            } else {
                let outcome = Arc::clone(&kept.outcome);
                work.kept.remove(key);
                return Ok(Admission::Kept(outcome));
            }
        }
        if let Some(bytes) = saved {
            return Ok(Admission::Saved(bytes));
        }
        if let Some(pending) = work.active.get(key) {
            return if pending.digest == digest {
                Ok(Admission::Attach(pending.answer.subscribe()))
            } else {
                Err(conflict())
            };
        }
        if work.active.len() >= MAX_READING {
            return Ok(Admission::Busy);
        }
        let (sender, answer) = watch::channel(None);
        work.active.insert(
            key.clone(),
            Pending {
                digest: digest.to_owned(),
                answer: sender,
            },
        );
        let worker = Worker {
            work: Some(Arc::clone(&self.work)),
            key: key.clone(),
            digest: digest.to_owned(),
        };
        Ok(Admission::Start(worker, answer))
    }
}

impl Worker {
    fn settle(mut self, result: Outcome) {
        let shared = self.work.take().expect("import work");
        let mut work = shared.lock().expect("import work");
        let pending = work
            .active
            .remove(&self.key)
            .expect("import worker owns its key");
        let outcome = Arc::new(result);
        let expires = Instant::now() + OUTCOME_TTL;
        let weak = Arc::downgrade(&shared);
        let key = self.key.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(expires).await;
            if let Some(shared) = weak.upgrade() {
                let mut work = shared.lock().expect("import work");
                if work
                    .kept
                    .get(&key)
                    .is_some_and(|kept| kept.expires == expires)
                {
                    work.kept.remove(&key);
                }
            }
        });
        // Release the slot before waking callers, and retain the result until
        // one reads it: a notified caller can still time out or disconnect.
        work.kept.insert(
            self.key.clone(),
            Kept {
                digest: pending.digest,
                outcome: Arc::clone(&outcome),
                expires,
                timer,
            },
        );
        let _ = pending.answer.send(Some(outcome));
    }
}

async fn replay(
    backend: &dyn Backend,
    request: &WriteRequest,
    key: &ReplyKey,
    digest: &str,
) -> Result<Option<Vec<u8>>, WriteFailure> {
    match backend.load_reply_with_step(request, key).await? {
        Some(stored) if stored.digest == digest => Ok(Some(stored.bytes)),
        Some(_) => Err(WriteFailure::at("records")(conflict())),
        None => Ok(None),
    }
}

async fn finish(
    backend: &dyn Backend,
    worker: &Worker,
    request: &WriteRequest,
) -> Result<Vec<u8>, WriteFailure> {
    let params = match request {
        WriteRequest::Project(params) => params,
        WriteRequest::Run(params) => return backend.run_with_step(params, &worker.digest).await,
    };
    if let Some(bytes) = replay(backend, request, &worker.key, &worker.digest).await? {
        return Ok(bytes);
    }
    let done = backend.project(params).await.map_err(|refusal| {
        let cause = refusal
            .detail
            .as_ref()
            .and_then(|detail| detail["cause"].as_str());
        if matches!(
            cause,
            Some("split_missing" | "snapshot_failed" | "migration_failed")
        ) {
            WriteFailure::at("snapshot")(refusal)
        } else {
            refusal.into()
        }
    })?;
    let bytes = encode(WorkReply::Done { done });
    let reply = StoredReply {
        digest: worker.digest.clone(),
        bytes,
    };
    backend
        .store_project_reply(&worker.key, &reply)
        .await
        .map_err(WriteFailure::at("records"))?;
    Ok(reply.bytes)
}

fn log_refusal(op: &str, request: Option<&WriteRequest>, failure: WriteFailure) -> Refusal {
    let WriteFailure { step, refusal } = failure;
    let (import_id, source_harness, source_session, destination_session) = match request {
        Some(WriteRequest::Run(params)) => (
            Some(params.import_id.as_str()),
            Some(params.source.harness.as_str()),
            Some(params.source.session.as_str()),
            Some(params.destination.session.as_str()),
        ),
        Some(WriteRequest::Project(params)) => (Some(params.import_id.as_str()), None, None, None),
        None => (None, None, None, None),
    };
    // Deserialization errors may quote input. Don't copy those quotes into logs.
    let message = match step {
        Some("decode") => "An import parameter is invalid.",
        Some("list") if refusal.code == "list_unreadable" => {
            "The sealed import list could not be read."
        }
        _ => &refusal.message,
    };
    tracing::warn!(op, code = %refusal.code, refusal_message = %message, step, import_id,
        source_harness, source_session, destination_session, "ck-mc: import write refused");
    refusal
}

fn require_prefrontal(caller: Caller) -> Result<(), Refusal> {
    if matches!(caller, Caller::Desktop) {
        return Err(Refusal::new(
            "not_permitted",
            "Only Prefrontal may check or write an import.",
            None,
        ));
    }
    Ok(())
}

pub(super) fn encode<T: Serialize>(result: T) -> Vec<u8> {
    serde_json::to_vec(&Reply { result }).expect("import replies serialize")
}

pub(super) fn conflict() -> Refusal {
    Refusal::new(
        "request_conflict",
        "This import key already has a different request body.",
        None,
    )
}

fn busy() -> Refusal {
    Refusal::new(
        "busy",
        "Import is busy; retry shortly.",
        Some(json!({"retry_after_ms": RETRY_AFTER_MS})),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(import_id: &str) -> ReplyKey {
        ReplyKey {
            op: IMPORT_RUN,
            import_id: import_id.into(),
            scope: "opencode2".into(),
            session: "source".into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_canceled_caller_leaves_exact_bytes_without_using_a_work_slot() {
        let service = Service::default();
        let target = key("target");
        let Ok(Admission::Start(worker, caller)) = service.admit(&target, "original", None) else {
            panic!("expected a worker for the first call");
        };
        worker.settle(Ok(b"exact bytes".to_vec()));
        drop(caller);

        let workers: Vec<_> = (0..MAX_READING)
            .map(|n| {
                let id = key(&n.to_string());
                let Ok(Admission::Start(worker, _)) = service.admit(&id, "digest", None) else {
                    panic!("a kept outcome used an active work slot");
                };
                worker
            })
            .collect();
        assert!(
            matches!(service.admit(&target, "changed", None), Err(e) if e.code == "request_conflict")
        );
        let Ok(Admission::Kept(outcome)) = service.admit(&target, "original", None) else {
            panic!("a matching caller must get the kept bytes even when no work slot is free");
        };
        assert_eq!(outcome.as_ref().as_deref().unwrap(), b"exact bytes");
        assert!(matches!(
            service.admit(&target, "original", None),
            Ok(Admission::Busy)
        ));
        drop(workers);
    }

    #[test]
    fn refusal_logs_identifiers_and_step_without_quoting_list_input() {
        let Request::Run(params) = Request::decode(include_bytes!(
            "../../testdata/mc-import-v1/run.request.json"
        ))
        .unwrap() else {
            panic!("expected an import.run request");
        };
        let request = WriteRequest::Run(Box::new(params));
        let input = "chat fragment must not reach logs";
        let (wire, log) = crate::test_log::logged(|| {
            log_refusal(
                IMPORT_RUN,
                Some(&request),
                WriteFailure::at("list")(Refusal::new("list_unreadable", input, None)),
            )
        });
        assert_eq!(wire.message, input);
        assert!(!log.contains(input), "{log}");
        for field in [
            "WARN",
            "ck-mc: import write refused",
            "import.run",
            "import-example",
            "list_unreadable",
            "step=",
            "opencode2",
            "ses_legacy_example",
            "ses_installed_example",
        ] {
            assert!(log.contains(field), "missing {field}: {log}");
        }
    }

    #[test]
    fn project_digest_and_encoding_leave_an_empty_old_projects_out() {
        #[derive(Serialize)]
        struct BeforeOldProjects<'a> {
            import_id: &'a str,
            project_id: &'a str,
            folders: &'a [String],
        }

        let plain: ProjectParams = serde_json::from_value(serde_json::json!({
            "import_id": "imp-1", "project_id": "pj-1", "folders": ["/a"]
        }))
        .unwrap();
        assert!(plain.old_projects.is_empty());
        let empty_explicit: ProjectParams = serde_json::from_value(serde_json::json!({
            "import_id": "imp-1", "project_id": "pj-1", "folders": ["/a"], "old_projects": []
        }))
        .unwrap();
        let before = BeforeOldProjects {
            import_id: "imp-1",
            project_id: "pj-1",
            folders: &["/a".to_owned()],
        };
        let legacy_bytes = serde_json::to_vec(&(IMPORT_PROJECT, before)).unwrap();
        let expected_digest = format!("{:x}", Sha256::digest(legacy_bytes));

        let plain_req = WriteRequest::Project(plain.clone());
        assert_eq!(plain_req.digest(), expected_digest);
        assert_eq!(
            WriteRequest::Project(empty_explicit).digest(),
            expected_digest
        );
        let value = serde_json::to_value(&plain).unwrap();
        assert!(value.get("old_projects").is_none(), "{value}");

        let with_ids = ProjectParams {
            old_projects: vec!["dir:abc".into()],
            ..plain
        };
        assert_ne!(
            WriteRequest::Project(with_ids.clone()).digest(),
            expected_digest
        );
        assert_eq!(
            serde_json::to_value(&with_ids).unwrap()["old_projects"],
            serde_json::json!(["dir:abc"])
        );
    }
}
