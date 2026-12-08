//! Admission, request dispatch and replay for the local legacy import service.

use super::wire::{
    CheckParams, CheckReply, ProjectDone, ProjectParams, Reply, Request, RunDone, RunParams,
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

pub const WAIT: Duration = Duration::from_secs(5);
pub const MAX_READING: usize = 2;
pub const RETRY_AFTER_MS: u64 = 2_000;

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
    async fn check(&self, params: CheckParams) -> Result<CheckReply, Refusal>;

    /// A read-only lookup in the module store. For run, retirement must be
    /// checked before handing out a receipt, even when a receipt exists.
    async fn load_reply(
        &self,
        request: &WriteRequest,
        key: &ReplyKey,
    ) -> Result<Option<StoredReply>, Refusal>;

    async fn project(&self, params: &ProjectParams) -> Result<ProjectDone, Refusal>;

    /// The digest is also needed by the run record while it is finishing.
    async fn run(&self, params: &RunParams, digest: &str) -> Result<RunDone, Refusal>;

    /// Persist only a completed operation. A run's finishing record becomes
    /// done in the same transaction that inserts its receipt.
    async fn store_reply(
        &self,
        key: &ReplyKey,
        destination_session: Option<&str>,
        reply: &StoredReply,
    ) -> Result<(), Refusal>;
}

type Outcome = Result<Vec<u8>, Refusal>;
type Receiver = watch::Receiver<Option<Outcome>>;
type Active = Arc<Mutex<HashMap<ReplyKey, Pending>>>;

struct Pending {
    digest: String,
    answer: Receiver,
}

enum Admission {
    Attach(Receiver),
    Start(Worker, Receiver),
    Busy,
}

/// Owns the key until the task settles, including if the task stops early.
struct Worker {
    active: Active,
    key: ReplyKey,
    digest: String,
    answer: watch::Sender<Option<Outcome>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.active.lock().expect("import work").remove(&self.key);
    }
}

#[derive(Default)]
pub struct Service {
    backend: Option<Arc<dyn Backend>>,
    active: Active,
}

impl Service {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self {
            backend: Some(backend),
            ..Self::default()
        }
    }

    pub async fn handle(&self, caller: Caller, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        let request = Request::decode(body)?;
        if matches!(caller, Caller::Desktop) && !matches!(request, Request::Scan(_)) {
            return Err(Refusal::new(
                "not_permitted",
                "Only Prefrontal may check or write an import.",
                None,
            ));
        }
        let backend = self.backend.as_ref().ok_or_else(|| {
            Refusal::new(
                "store_unavailable",
                "Import is not available in this build.",
                Some(json!({"cause": "unreadable"})),
            )
        })?;
        let request = match request {
            Request::Scan(params) => return Ok(encode(backend.scan(params).await?)),
            Request::Check(params) => return Ok(encode(backend.check(params).await?)),
            Request::Project(params) => WriteRequest::Project(params),
            Request::Run(params) => WriteRequest::Run(Box::new(params)),
        };
        let key = request.key();
        let digest = request.digest();
        let mut answer = match self.admit(&key, &digest)? {
            Admission::Attach(answer) => answer,
            Admission::Start(worker, answer) => {
                let backend = Arc::clone(backend);
                tokio::spawn(async move {
                    let result = finish(backend.as_ref(), &worker, &request).await;
                    // Release the key and slot before waking any caller. A
                    // refused body must not conflict with its next attempt.
                    worker.settle(result);
                });
                answer
            }
            Admission::Busy => {
                // A stored answer does not start work or need a slot.
                if let Ok(replay) =
                    tokio::time::timeout(WAIT, replay(backend.as_ref(), &request, &key, &digest))
                        .await
                {
                    if let Some(bytes) = replay? {
                        return Ok(bytes);
                    }
                }
                return Err(Refusal::new(
                    "busy",
                    "Two import operations are already running; retry shortly.",
                    Some(json!({"retry_after_ms": RETRY_AFTER_MS})),
                ));
            }
        };
        let completed = tokio::time::timeout(WAIT, answer.wait_for(Option::is_some)).await;
        match completed {
            Ok(Ok(outcome)) => outcome.clone().expect("waited for an outcome"),
            Ok(Err(_)) => Err(Refusal::new(
                "internal",
                "The import stopped without an answer; send the same request again.",
                None,
            )),
            Err(_) => Ok(encode(WorkReply::<()>::Running {
                state: RunningState::Running,
                retry_after_ms: RETRY_AFTER_MS,
            })),
        }
    }

    fn admit(&self, key: &ReplyKey, digest: &str) -> Result<Admission, Refusal> {
        let mut active = self.active.lock().expect("import work");
        if let Some(pending) = active.get(key) {
            return if pending.digest == digest {
                Ok(Admission::Attach(pending.answer.clone()))
            } else {
                Err(conflict())
            };
        }
        if active.len() >= MAX_READING {
            return Ok(Admission::Busy);
        }
        let (sender, answer) = watch::channel(None);
        active.insert(
            key.clone(),
            Pending {
                digest: digest.to_owned(),
                answer: answer.clone(),
            },
        );
        let worker = Worker {
            active: Arc::clone(&self.active),
            key: key.clone(),
            digest: digest.to_owned(),
            answer: sender,
        };
        Ok(Admission::Start(worker, answer))
    }
}

impl Worker {
    fn settle(self, result: Outcome) {
        let answer = self.answer.clone();
        drop(self);
        let _ = answer.send(Some(result));
    }
}

async fn replay(
    backend: &dyn Backend,
    request: &WriteRequest,
    key: &ReplyKey,
    digest: &str,
) -> Result<Option<Vec<u8>>, Refusal> {
    match backend.load_reply(request, key).await? {
        Some(stored) if stored.digest == digest => Ok(Some(stored.bytes)),
        Some(_) => Err(conflict()),
        None => Ok(None),
    }
}

async fn finish(backend: &dyn Backend, worker: &Worker, request: &WriteRequest) -> Outcome {
    if let Some(bytes) = replay(backend, request, &worker.key, &worker.digest).await? {
        return Ok(bytes);
    }
    let (destination_session, bytes) = match request {
        WriteRequest::Project(params) => (
            None,
            encode(WorkReply::Done {
                done: backend.project(params).await?,
            }),
        ),
        WriteRequest::Run(params) => (
            Some(params.destination.session.as_str()),
            encode(WorkReply::Done {
                done: backend.run(params, &worker.digest).await?,
            }),
        ),
    };
    let reply = StoredReply {
        digest: worker.digest.clone(),
        bytes,
    };
    backend
        .store_reply(&worker.key, destination_session, &reply)
        .await?;
    Ok(reply.bytes)
}

fn encode<T: Serialize>(result: T) -> Vec<u8> {
    serde_json::to_vec(&Reply { result }).expect("import replies serialize")
}

fn conflict() -> Refusal {
    Refusal::new(
        "request_conflict",
        "This import key already has a different request body.",
        None,
    )
}
