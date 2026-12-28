//! The `agent-data` internal service: how Entorhinal's requests reach the
//! participant, and the rules every op shares.
//!
//! Every request takes the same steps, in this order:
//!
//! 1. Admission. Only the caller the daemon stamped as `reserved:entorhinal`
//!    is served. Any other caller is refused `caller_forbidden` before its
//!    body is parsed, so it learns nothing about the request or about what
//!    this machine holds.
//! 2. Decoding, with the contract crate's own types only. A request that
//!    does not decode is refused `invalid_request` before any state is read.
//! 3. For the six ops that change state: the op runs under its cut's lock;
//!    a repeat of a request already answered gets the first reply's bytes
//!    back, and another request under the same `(cutId, op)` is refused
//!    `id_reused`. Only then do the step machine and the one-ref-set rule
//!    decide whether the op may run, and the reply is made durable, with
//!    its receipt, before the lock is let go.
//!
//! The reads (`describe`, `busy`, `status`) are answered afresh every time.
//! Every refusal is checked against the codes its op may use, so a code the
//! contract does not allow for an op never leaves this module.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use contract::describe::{sync_class, DescribeReply, Store};
use contract::errors::{may_refuse, Detail, ErrorBody, InvalidStateDetail, RefusalCode};
use contract::idempotency::{self, Repeat};
use contract::refs::CutId;
use contract::request::Request;
use contract::status::StatusReply;
use contract::step::{self, Step, StepRefusal};
use contract::Op;
use cortexkit_role_agent_data as contract;
use cortexkit_role_compaction::read::SessionRef;
use serde::Serialize;
use serde_json::Value;

use super::journal::{Contents, Cut, Journal, MovingState, Receipt};
use super::snapshot;
use crate::client::{DoorRefusal, EntorhinalRefusal};

/// The stores `describe` declares, each with its sync class: the session's
/// own history (summaries, notes and waiting facts), its machine-local state
/// in `sessions.db`, the project memories every agent of a project shares, and
/// the search indexes, which each machine rebuilds for itself.
const STORES: &[(&str, &str)] = &[
    ("session-history", sync_class::AGENT),
    ("session-state", sync_class::MACHINE_LOCAL),
    ("project-memory", sync_class::SHARED_MERGED),
    ("indexes", sync_class::MACHINE_LOCAL),
];

/// How long `describe` waits for the daemon's catalog. A catalog that does
/// not answer in time counts as one that could not be read.
const CATALOG_BUDGET: Duration = Duration::from_secs(5);

/// What the service needs from the module it runs in. The module itself
/// ([`crate::module::Module`]) is the one real host; tests use stand-ins.
pub trait Host: Send + Sync {
    /// The move journal and its gate.
    fn journal(&self) -> &Journal;
    /// Whether a summarizer run, or a second summarizer turn one started,
    /// is in flight for the session in this process.
    fn historian_running(&self, session: &SessionRef) -> bool;
    /// Ask the session's worker whether a view it offered the runner is
    /// still unconfirmed, waiting at most `budget` for its answer.
    fn probe(&self, session: &SessionRef, budget: Duration) -> impl Future<Output = Probe> + Send;
    /// Where `mc.db` is, when the module has one.
    fn context_db(&self) -> Option<PathBuf>;
    /// Schema found when opening this host's session store, if present.
    fn sessions_version(&self) -> Option<u32> {
        None
    }
    /// The ids of the modules that would answer a route for `capability`
    /// now: listed in the daemon's catalog with the claim, ready, and
    /// verified by their launch nonce ([`ready_participants`]).
    fn ready_participants(
        &self,
        capability: &str,
    ) -> impl Future<Output = Result<Vec<String>, String>> + Send;
    /// One request to Entorhinal's management surface: its reply's bytes,
    /// its refusal, or `None` when Entorhinal did not answer.
    fn entorhinal(
        &self,
        body: Vec<u8>,
    ) -> impl Future<Output = Option<Result<Vec<u8>, EntorhinalRefusal>>> + Send;
    /// Stop the session's worker between two jobs for a move's `prepare`,
    /// waiting at most `budget` for it to get there. The worker stays
    /// parked until the returned [`Parked`] is dropped, so no job of the
    /// session runs while `prepare` checks, freezes and reads it.
    fn park(&self, session: &SessionRef, budget: Duration) -> impl Future<Output = Park> + Send;
    /// Run the jobs the session's worker held while a move held it, once the
    /// move no longer does.
    fn resume(&self, session: &SessionRef);
    /// Drop everything this process keeps for a session released to another
    /// machine by `cut`: its worker with the jobs it held, its Setup, its
    /// cached project and what the app reads hold for it.
    fn forget(&self, session: &SessionRef, cut: &str);
    /// Drop everything this process keeps for a session whose rows `cut`
    /// just replaced with another machine's copy: its worker with the jobs
    /// it held, its Setup, and the cached project and app-read projection
    /// of the session under any runner, since context and app reads match
    /// the session by harness and id.
    fn reset(&self, session: &SessionRef, cut: &str);
    /// Whether the session has a worker in this process: a Setup started
    /// it, and only a move's release or install drops it.
    fn active(&self, session: &SessionRef) -> bool;
    /// Every row `sessions.db` holds for the session, per table, for an undo
    /// image; an empty object when it holds none.
    fn state_rows(&self, session: &SessionRef) -> Result<Value, String>;
    /// Delete every row `sessions.db` holds for the session, in one
    /// transaction.
    fn clear_state(&self, session: &SessionRef) -> Result<(), String>;
    /// Whose memories the session's tools can name, as far as `mc.db`
    /// doesn't say.
    fn memory_owners(&self, _session: &SessionRef) -> crate::moved_numbers::Owners {
        crate::moved_numbers::Owners::default()
    }

    /// An installed archive or move brought in rows a legacy key still owns.
    fn wake_legacy_projects(&self) {}
    /// A session `activate` installed here is served again: what reads
    /// the module serves before the session's first Setup may name it.
    fn activated(&self, _session: &SessionRef) {}
    /// One call to Engram's session door, given at most `deadline`: the
    /// reply's `result`, or the door's refusal.
    fn door(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> impl Future<Output = Result<Value, DoorRefusal>> + Send;
    /// This module's stream on the door, `reserved:<module id>`.
    fn stream(&self) -> String;
}

/// Where a session's worker is when `prepare` asks it to stop.
#[derive(Debug)]
pub enum Park {
    /// The session has no worker in this process, so nothing of it runs.
    NoWorker,
    Parked(Parked),
    /// The worker did not get there within the budget.
    NoAnswer,
}

/// A parked worker. Dropping this lets it take its next job.
#[derive(Debug)]
pub struct Parked {
    /// Whether a view the worker offered the runner is still unconfirmed.
    pub view_unconfirmed: bool,
    pub release: tokio::sync::oneshot::Sender<()>,
}

/// What a session's worker answered when asked about its views.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// The session has no worker in this process, so nothing of it runs.
    NoWorker,
    Answered {
        view_unconfirmed: bool,
    },
    /// The worker did not answer within the budget.
    NoAnswer,
}

/// A state-changing op that succeeded: the reply to send and record, any
/// further journal change to make in the same write as its receipt, and
/// what to do once both are durable.
pub(crate) struct Done {
    pub reply: Vec<u8>,
    pub edit: JournalEdit,
    pub after: Vec<After>,
}

type JournalEdit =
    Box<dyn FnOnce(&mut Contents, &dyn Fn(&SessionRef) -> bool) -> Result<(), ErrorBody> + Send>;

impl Done {
    pub fn reply<T: Serialize>(reply: &T) -> Self {
        Self {
            reply: canonical(reply),
            edit: Box::new(|_, _| Ok(())),
            after: Vec::new(),
        }
    }
}

/// Work an op leaves for after its journal change is durable, because it
/// must not happen if that change is lost: in-memory state a restart would
/// not have, and files the journal still names until then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum After {
    /// Run the jobs the session's worker held during the move.
    Resume(SessionRef),
    /// Drop what this process keeps for a session released by this cut.
    Forget(SessionRef, String),
    /// Delete a move file, or a folder of them, that nothing names any more.
    Remove(PathBuf),
    /// Say that a session a move installed here is served again.
    Activated(SessionRef, String),
    /// Remove SQLite holds after the journal that owned them was changed.
    ClearOutgoing(PathBuf, Vec<(SessionRef, String)>),
    /// Drop backup comparisons after the real move comparison is durable.
    ClearRestoredBaselines(PathBuf, Vec<SessionRef>),
    LegacyProjectRows,
}

async fn carry_out<H: Host>(host: &H, after: Vec<After>) {
    for step in after {
        match step {
            After::LegacyProjectRows => host.wake_legacy_projects(),
            After::Resume(session) => host.resume(&session),
            After::ClearOutgoing(db, holds) => {
                super::source::clear_outgoing(host.journal(), &db, holds).await
            }
            After::ClearRestoredBaselines(db, sessions) => {
                if let Err(error) = super::source::blocking(&db, move |conn| {
                    let mut present = Vec::new();
                    for session in sessions {
                        if super::restored_baseline::read(conn, &session.harness, &session.session)
                            .map_err(|error| error.to_string())?
                            .is_some()
                        {
                            present.push(session);
                        }
                    }
                    if present.is_empty() {
                        return Ok(());
                    }
                    let tx = conn.transaction().map_err(|error| error.to_string())?;
                    for session in present {
                        super::restored_baseline::remove(&tx, &session.harness, &session.session)
                            .map_err(|error| error.to_string())?;
                    }
                    tx.commit().map_err(|error| error.to_string())
                })
                .await
                {
                    tracing::warn!(error = %error.message, "ck-mc: could not clear backup baselines superseded by an agent-data move");
                }
            }
            After::Forget(session, cut) => {
                tracing::info!(
                    cut = %cut,
                    runner = %session.runner,
                    harness = %session.harness,
                    session = %session.session,
                    "ck-mc: session: released by an agent-data cut; refusing session_moved here and dropping its worker, Setup and cached project"
                );
                host.forget(&session, &cut);
            }
            After::Activated(session, cut) => {
                tracing::info!(
                    cut = %cut,
                    runner = %session.runner,
                    harness = %session.harness,
                    session = %session.session,
                    "ck-mc: session: activated by an agent-data cut and served again from the rows the move installed"
                );
                host.activated(&session);
            }
            After::Remove(path) => {
                let removed = if path.is_file() {
                    std::fs::remove_file(&path)
                } else {
                    std::fs::remove_dir_all(&path)
                };
                match removed {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => tracing::warn!(
                        path = %path.display(),
                        %error,
                        "ck-mc: agent-data could not delete a directory holding only a finished move's snapshot; it can be deleted by hand"
                    ),
                }
            }
        }
    }
}

/// The service. One per module; it holds the per-cut op locks.
pub struct Service {
    /// Whether this build serves moves at all ([`super::switch`]).
    enabled: bool,
    locks: CutLocks,
    store_version_unreadable: AtomicBool,
}

impl Service {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            locks: CutLocks::default(),
            store_version_unreadable: AtomicBool::new(false),
        }
    }

    /// Whether the manifest declares the service and its requests are
    /// served.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Answer one request from `caller`, the principal the daemon stamped
    /// on the route (`reserved:<module id>`), with the reply's bytes or the
    /// contract's refusal.
    pub async fn handle<H: Host>(
        &self,
        host: &H,
        caller: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, ErrorBody> {
        if !contract::caller_admitted(caller) {
            return Err(ErrorBody::new(
                RefusalCode::CallerForbidden,
                format!("Only {} may call agent-data.", contract::ADMITTED_CALLER),
            ));
        }
        // The transport binds no agent-data route while moves are off; this
        // keeps a request that reaches the service anyway from running.
        if !self.enabled {
            return Err(ErrorBody::new(
                RefusalCode::Unavailable,
                "agent-data moves are off in this build of ck-mc.",
            ));
        }
        let request = decode(body)?;
        let op = request.op();
        let answer = match &request {
            Request::Describe(_) => describe(host, &self.store_version_unreadable).await,
            Request::Busy(busy) => super::busy::busy(host, &busy.refs).await,
            Request::Status(status) => status_reply(host.journal(), status.cut_id.as_str()),
            Request::Diverged(diverged) => {
                super::receiver::diverged(host, diverged.cut_id.as_str(), &diverged.refs).await
            }
            _ => match self
                .keyed_then(
                    host.journal(),
                    &request,
                    |key| host.active(key),
                    |cut| run(host, &request, cut),
                )
                .await
            {
                Ok((reply, after)) => {
                    carry_out(host, after).await;
                    Ok(reply)
                }
                Err(refusal) => Err(refusal),
            },
        };
        answer.map_err(|refusal| allowed(op, refusal))
    }

    /// [`Self::keyed_then`], leaving out what the op leaves for afterwards.
    #[cfg(test)]
    pub(crate) async fn keyed<F, Fut>(
        &self,
        journal: &Journal,
        request: &Request,
        run: F,
    ) -> Result<Vec<u8>, ErrorBody>
    where
        F: FnOnce(Option<Cut>) -> Fut,
        Fut: Future<Output = Result<Done, ErrorBody>>,
    {
        self.keyed_then(journal, request, |_| false, run)
            .await
            .map(|(reply, _)| reply)
    }

    /// Run a state-changing op under its cut's lock. The lock is taken
    /// before the receipt is looked up and held until the reply and its
    /// receipt are durable, so a second request for the cut, a repeat of
    /// this one included, waits and then replays the receipt or runs
    /// against the state this one left.
    /// `run` gets the cut's record as it stands, and only runs for a first
    /// request the step machine and one-ref-set rule allow. A refusal records
    /// nothing, so the same request is decided afresh next time. A replayed
    /// reply leaves nothing to do afterwards: the first one did it.
    async fn keyed_then<F, Fut>(
        &self,
        journal: &Journal,
        request: &Request,
        active: impl Fn(&SessionRef) -> bool,
        run: F,
    ) -> Result<(Vec<u8>, Vec<After>), ErrorBody>
    where
        F: FnOnce(Option<Cut>) -> Fut,
        Fut: Future<Output = Result<Done, ErrorBody>>,
    {
        let (cut_id, op) = idempotency::key(request).expect("a state-changing op carries a cutId");
        let cut_id = cut_id.as_str().to_owned();
        let refs = request
            .refs()
            .expect("every state-changing op carries refs")
            .clone();
        let _lock = self.locks.lock(&cut_id).await;
        let contents = journal.contents().ok_or_else(journal_unreadable)?;
        let record = contents.cuts.get(&cut_id).cloned();
        if let Some(receipt) = record
            .as_ref()
            .and_then(|cut| cut.receipts.get(op.method()))
        {
            let recorded = recorded_request(op, receipt)?;
            let recorded = with_restore_source(recorded, record.as_ref());
            match idempotency::compare(&recorded, request) {
                Repeat::Replay => return Ok((receipt.reply.clone().into_bytes(), Vec::new())),
                Repeat::Reused => {
                    return Err(ErrorBody::new(
                        RefusalCode::IdReused,
                        format!(
                            "Cut {cut_id} already answered {} for another request.",
                            op.method()
                        ),
                    ))
                }
                Repeat::NewKey | Repeat::Exempt => {}
            }
        }
        let current = record.as_ref().map_or(Step::None, |cut| cut.step);
        let next = step::advance(op, current).map_err(|refusal| step_refused(&cut_id, refusal))?;
        check_source_cut(request, record.as_ref(), current)?;
        step::check_ref_set(
            op,
            current,
            record.as_ref().and_then(|cut| cut.refs.as_ref()),
            &refs,
        )
        .map_err(|detail| {
            ErrorBody::with_typed_detail(
                Detail::InvalidState(detail),
                format!("Cut {cut_id} started with another set of refs; every later op must name the same set."),
            )
        })?;
        let Done { reply, edit, after } = run(record).await?;
        let receipt = receipt(request, &reply);
        // Only the first op of a side fixes the ref set: `prepare` on the
        // source, `import` on the receiver. An abort of a cut never seen
        // here has no set.
        let starts = matches!(op, Op::Prepare | Op::Import);
        journal
            .try_change(move |contents| {
                let cut = contents.cuts.entry(cut_id).or_default();
                cut.step = next;
                if starts {
                    cut.refs = Some(refs);
                }
                cut.receipts.insert(op.method().to_owned(), receipt);
                edit(contents, &active)
            })
            .map_err(|error| {
                ErrorBody::new(
                    RefusalCode::Unavailable,
                    format!(
                        "The reply could not be recorded ({error}); send the same request again."
                    ),
                )
            })??;
        super::crash::point(&format!("{} recorded", op.method())).await;
        Ok((reply, after))
    }

    /// Finish, at startup, every install the journal records as started:
    /// each cut with a session being installed runs its `activate` again, as
    /// a repeat of the request would. It resumes at the install and writes
    /// the same receipt the driver's own repeat then gets back. This runs
    /// whether or not this build serves moves (the agent-data service can be
    /// switched off), because a session being installed is refused until its
    /// install is finished. A cut that fails stays being
    /// installed until the driver repeats `activate` or the next start.
    pub async fn recover<H: Host>(&self, host: &H) {
        let Some(contents) = host.journal().contents() else {
            return;
        };
        let cuts: std::collections::BTreeSet<String> = contents
            .sessions
            .iter()
            .filter_map(|entry| entry.moving.as_ref())
            .filter(|moving| moving.state == MovingState::Activating)
            .map(|moving| moving.cut.clone())
            .collect();
        for cut in cuts {
            let Some(refs) = contents
                .cuts
                .get(&cut)
                .and_then(|record| record.refs.clone())
            else {
                tracing::error!(
                    cut = %cut,
                    "ck-mc: agent-data cut: sessions are being installed but their refs were not recorded; refusing session_moving until the journal is repaired"
                );
                continue;
            };
            let mut params = serde_json::json!({"refs": refs, "cutId": cut});
            // A restore's driver repeats activate with the archive's cut, so
            // the receipt recorded here must name it too.
            if let Some(source) = contents.cuts.get(&cut).and_then(restore_source) {
                params["sourceCutId"] = Value::String(source.as_str().to_owned());
            }
            let request = match Request::decode(Op::Activate.method(), &params) {
                Ok(request) => request,
                Err(refusal) => {
                    tracing::error!(
                        cut = %cut,
                        error = %refusal.message,
                        "ck-mc: agent-data cut: installation cannot resume because the recorded refs do not make an activate request"
                    );
                    continue;
                }
            };
            tracing::info!(
                cut = %cut,
                "ck-mc: agent-data cut: finishing the install that the last run of ck-mc started"
            );
            match self
                .keyed_then(
                    host.journal(),
                    &request,
                    |key| host.active(key),
                    |record| run(host, &request, record),
                )
                .await
            {
                Ok((_, after)) => {
                    carry_out(host, after).await;
                    tracing::info!(
                        cut = %cut,
                        "ck-mc: agent-data cut: activated; its sessions are served again"
                    );
                }
                Err(refusal) => tracing::warn!(
                    cut = %cut,
                    code = %refusal.code.as_str(),
                    error = %refusal.message,
                    "ck-mc: agent-data cut: the install could not finish; refusing session_moving until activate is sent again or ck-mc starts again"
                ),
            }
        }
    }
}

fn check_source_cut(request: &Request, record: Option<&Cut>, step: Step) -> Result<(), ErrorBody> {
    let supplied = match request {
        Request::Activate(cut) | Request::Abort(cut) => cut.source_cut_id.as_ref(),
        _ => return Ok(()),
    };
    if let Some(in_progress) = record
        .and_then(|cut| cut.activate_request.as_ref())
        .filter(|_| matches!(request, Request::Activate(_)))
    {
        let digest = snapshot::sha256_hex(receipt(request, b"").request.as_bytes());
        if *in_progress != digest {
            return Err(ErrorBody::new(
                RefusalCode::IdReused,
                "Activation already began for a different request for this cut.",
            ));
        }
    }
    // An abort can be the first message this participant gets, if another
    // participant refused before the driver sent this one an import.
    if step != Step::None && supplied != record.and_then(restore_source).as_ref() {
        return Err(ErrorBody::with_typed_detail(
            Detail::InvalidState(InvalidStateDetail::new(step)),
            "sourceCutId must match the import of this cut; a plain move does not name one.",
        ));
    }
    Ok(())
}

/// What a state-changing op does once the step machine allows it: the
/// source's ops, the receiver's, and an abort, which goes to the side that
/// started the cut here. An abort of a cut never seen here touches no data
/// and only records the cut aborted, so a delayed `prepare` or `import` for
/// it is refused afterwards.
async fn run<H: Host>(host: &H, request: &Request, cut: Option<Cut>) -> Result<Done, ErrorBody> {
    use super::{receiver, source};
    match request {
        Request::Prepare(prepare) => {
            source::prepare(host, prepare.cut_id.as_str(), &prepare.refs).await
        }
        Request::Export(export) => {
            let cut = cut.expect("the step machine lets export run only after prepare");
            source::export(host, export.cut_id.as_str(), &cut, &export.refs).await
        }
        Request::Release(release) => {
            let cut = cut.expect("the step machine lets release run only after export");
            source::release(host, release.cut_id.as_str(), &cut, &release.target)
        }
        Request::Import(import) => {
            receiver::import(
                host,
                import.cut_id.as_str(),
                &import.refs,
                import.source_cut_id.as_ref().map(CutId::as_str),
            )
            .await
        }
        Request::Activate(activate) => {
            let cut = cut.expect("the step machine lets activate run only after import");
            let digest = snapshot::sha256_hex(receipt(request, b"").request.as_bytes());
            receiver::activate(host, activate.cut_id.as_str(), &cut, digest).await
        }
        Request::Abort(abort) => match cut {
            Some(cut) if cut.step == Step::Imported => {
                receiver::abort(host, abort.cut_id.as_str(), &cut).await
            }
            _ => source::abort(host, abort.cut_id.as_str()).await,
        },
        _ => Err(not_served_yet(request.op())),
    }
}

/// The refusal for an op this build does not carry out yet. `unavailable`
/// records nothing, so the driver may send the same request again later.
pub(crate) fn not_served_yet(op: Op) -> ErrorBody {
    ErrorBody::new(
        RefusalCode::Unavailable,
        format!("{} is not served by this build of ck-mc yet.", op.method()),
    )
}

/// `{"method": ..., "params": ...}`, decoded with the contract's types.
/// Absent params are an empty object, which only `describe` accepts.
fn decode(body: &[u8]) -> Result<Request, ErrorBody> {
    let invalid = |message: &str| ErrorBody::new(RefusalCode::InvalidRequest, message);
    let value: Value =
        serde_json::from_slice(body).map_err(|_| invalid("The request is not JSON."))?;
    let envelope = value
        .as_object()
        .ok_or_else(|| invalid("The request is not a JSON object."))?;
    if envelope
        .keys()
        .any(|key| key != "method" && key != "params")
    {
        return Err(invalid(
            "The request has a member other than method and params.",
        ));
    }
    let method = envelope
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("The request names no method."))?;
    let params = envelope
        .get("params")
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));
    // The shared decoder accepts fields for features ck-mc doesn't advertise.
    // Refuse them before dispatch can start a move that ignores those fields.
    let unsupported = match Op::from_method(method) {
        Some(Op::Prepare) if params.get("others").is_some() => Some("others"),
        Some(Op::Diverged | Op::Import | Op::Activate) if params.get("carried").is_some() => {
            Some("carried")
        }
        _ => None,
    };
    if let Some(field) = unsupported {
        // Keep the unknown-field refusal that earlier versions sent, including
        // the message a caller can display.
        let error = <serde_json::Error as serde::de::Error>::unknown_field(
            field,
            &["refs", "cutId", "sourceCutId"],
        );
        return Err(invalid(&error.to_string()));
    }
    Request::decode(method, &params)
}

/// A refusal the op may give, or `unavailable` naming the one it may not,
/// so a slip in this module never puts a code on the wire that the driver
/// would read wrongly for this op.
fn allowed(op: Op, refusal: ErrorBody) -> ErrorBody {
    if may_refuse(op, &refusal.code) {
        return refusal;
    }
    tracing::warn!(
        method = %op.method(),
        code = %refusal.code.as_str(),
        error = %refusal.message,
        "ck-mc: agent-data operation returned a refusal the contract does not allow; answering unavailable"
    );
    ErrorBody::new(
        RefusalCode::Unavailable,
        format!(
            "{} failed: {} ({})",
            op.method(),
            refusal.message,
            refusal.code.as_str()
        ),
    )
}

/// `describe`. The kinds are computed on every call from the catalog: a
/// kind is declared only while its owner would answer now, that is while
/// the catalog lists the owner as an `agent-data/v1` participant that is
/// ready and verified. Entorhinal lets a move go ahead once some
/// participant covers every ref, so a kind declared while its owner cannot
/// answer would let a session move by Magic Context alone and arrive
/// without its transcript. The catalog cannot rule out the owner stopping
/// between this read and Entorhinal's call to it; the move's later steps
/// then fail at that owner. When the catalog cannot be read, or does not
/// answer in time, nothing is declared, for the same reason. While a kind is
/// declared, the reply also says which snapshot formats this build writes
/// and reads ([`super::formats`]), so Entorhinal can refuse a restore of a
/// file this build cannot install before anything is frozen.
async fn describe<H: Host>(host: &H, unreadable: &AtomicBool) -> Result<Vec<u8>, ErrorBody> {
    let providers = match tokio::time::timeout(
        CATALOG_BUDGET,
        host.ready_participants(contract::PROVIDES),
    )
    .await
    {
        Ok(Ok(providers)) => providers,
        Ok(Err(error)) => {
            tracing::warn!(
                %error,
                "ck-mc: agent-data describe declares no ref kinds because the daemon's catalog could not be read"
            );
            Vec::new()
        }
        Err(_) => {
            tracing::warn!(
                    "ck-mc: agent-data describe declares no ref kinds: the daemon's catalog did not answer in time"
                );
            Vec::new()
        }
    };
    let mut ref_kinds: Vec<String> = super::resolve::REF_KINDS
        .iter()
        .filter(|(_, owner)| providers.iter().any(|provider| provider == owner))
        .map(|(kind, _)| (*kind).to_owned())
        .collect();
    if !ref_kinds.is_empty() {
        let compatibility = if let Some(db) = host.context_db() {
            super::source::blocking(&db, |conn| {
                crate::context_db::schema_compatibility(conn).map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.message)
        } else {
            Err("mc.db is not open".into())
        };
        let ready = match compatibility {
            Ok((_, status)) => {
                unreadable.store(false, Ordering::Relaxed);
                // Still declare the kinds we own. Otherwise a move could
                // succeed without this module and silently miss its history.
                status.can_serve()
            }
            Err(reason) => {
                if !unreadable.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%reason, "ck-mc: agent-data describe declares no ref kinds because the mc.db version could not be read");
                }
                false
            }
        };
        if !ready {
            ref_kinds.clear();
        }
    }
    let stores = STORES
        .iter()
        .map(|(name, class)| Store::new(*name, *class))
        .collect();
    // Formats are declared per ref kind, so a reply that declares no kind
    // sends none and stays as a build before formats answered.
    let formats = (!ref_kinds.is_empty()).then(|| super::formats::formats(&ref_kinds));
    let mut reply = DescribeReply::new(ref_kinds, stores, false).with_archive(true);
    if let Some(formats) = formats {
        reply = reply.with_formats(formats);
    }
    Ok(canonical(&reply))
}

pub use mc_ports::runner_capabilities::ready_participants;

/// `status`: the step the cut has reached here, `none` for a cut never seen.
fn status_reply(journal: &Journal, cut: &str) -> Result<Vec<u8>, ErrorBody> {
    let contents = journal.contents().ok_or_else(journal_unreadable)?;
    let step = contents.cuts.get(cut).map_or(Step::None, |cut| cut.step);
    Ok(canonical(&StatusReply::new(step)))
}

pub(crate) fn journal_unreadable() -> ErrorBody {
    ErrorBody::new(
        RefusalCode::Unavailable,
        "The agent-data move journal cannot be read, so no move step runs until it is repaired or restored.",
    )
}

fn step_refused(cut: &str, refusal: StepRefusal) -> ErrorBody {
    match refusal {
        StepRefusal::CutUnknown => ErrorBody::new(
            RefusalCode::CutUnknown,
            format!("Cut {cut} has no earlier step on this machine."),
        ),
        StepRefusal::InvalidState { step } => ErrorBody::with_typed_detail(
            Detail::InvalidState(InvalidStateDetail::new(step)),
            format!(
                "Cut {cut} is {} here, so this op is out of order.",
                step.as_str()
            ),
        ),
    }
}

/// The receipt of a request and the reply it got. The request is kept with
/// its refs sorted, as canonical JSON, so a repeat is compared with it the
/// way the contract compares requests.
pub(crate) fn receipt(request: &Request, reply: &[u8]) -> Receipt {
    Receipt {
        request: String::from_utf8(canonical(&request.with_sorted_refs().params()))
            .expect("canonical JSON is UTF-8"),
        reply: String::from_utf8(reply.to_vec()).expect("replies are JSON text"),
    }
}

/// The request a receipt recorded, decoded again with this build's contract
/// types.
///
/// A restore's receipts name `sourceCutId` inside this text, so the previous
/// build still reads the journal. Its wire decoder rejects requests with
/// that member, including abort, as `invalid_request` before checking for a
/// receipt. The driver does not retry that refusal.
fn recorded_request(op: Op, receipt: &Receipt) -> Result<Request, ErrorBody> {
    serde_json::from_str::<Value>(&receipt.request)
        .ok()
        .and_then(|params| Request::decode(op.method(), &params).ok())
        .ok_or_else(|| {
            ErrorBody::new(
                RefusalCode::Unavailable,
                format!(
                    "The recorded request for {} cannot be read back.",
                    op.method()
                ),
            )
        })
}

/// The cut an archive file was sealed under, when this cut is a restore from
/// that file: the `sourceCutId` of the cut's recorded `import`. The step and
/// receipts stay keyed by the restore's own cut; this is only what later
/// steps of the same restore name beside it.
pub(crate) fn restore_source(record: &Cut) -> Option<CutId> {
    let receipt = record.receipts.get(Op::Import.method())?;
    match recorded_request(Op::Import, receipt).ok()? {
        Request::Import(import) => import.source_cut_id,
        _ => None,
    }
}

/// An older build can finish an interrupted activation at startup and
/// record it without `sourceCutId`. Recover its identity from the import
/// receipt before comparing; a request without the member still differs.
fn with_restore_source(recorded: Request, record: Option<&Cut>) -> Request {
    let Some(source) = record.and_then(restore_source) else {
        return recorded;
    };
    match recorded {
        Request::Activate(first) if first.source_cut_id.is_none() => {
            Request::Activate(first.with_source_cut_id(source))
        }
        recorded => recorded,
    }
}

/// RFC 8785 canonical JSON: the same reply always has the same bytes.
pub(crate) fn canonical<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
    serde_jcs::to_vec(value).expect("replies serialize")
}

#[cfg(test)]
impl Service {
    pub(crate) fn observe_cut_mutex(&self, cut: &str) -> std::sync::Weak<tokio::sync::Mutex<()>> {
        let locks = self.locks.0.lock().expect("agent-data cut locks");
        Arc::downgrade(locks.get(cut).expect("the first request owns the cut lock"))
    }
}

/// One async lock per cut (one move attempt). Ops on one cut run one at a
/// time, also across their calls to Engram's session door, the daemon's
/// catalog and Entorhinal; ops on different cuts never wait for each other.
/// A lock nobody holds or waits for is dropped the next time a lock is
/// taken.
#[derive(Default)]
struct CutLocks(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl CutLocks {
    async fn lock(&self, cut: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().expect("agent-data cut locks");
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            Arc::clone(locks.entry(cut.to_owned()).or_default())
        };
        lock.lock_owned().await
    }
}
