//! `mc-harness-switch/v1`: the operations prefrontal calls on this module
//! when a person moves an agent's chat to another harness on the same computer.
//! Prefrontal runs the flow; this module checks that the chat's memory can
//! move (`move.check`) and moves it (`move.run`). Both run the same mover
//! as the operator's `ck-mc move-in`, unchanged, on a list the runner that
//! sealed it serves by reference ([`list`]).
//!
//! The route is admitted at bind only to prefrontal's module, by the
//! principal the daemon attests (see the transport's admission). Requests
//! are `{method, params}`; answers travel as `{"result": …}` and refusals
//! as error frames with a code.
//!
//! Repeating a call is safe. Each operation remembers its work for
//! `(switch_id, operation)` together with a digest of the request: the
//! identical request attaches to the work in flight or gets its finished
//! answer again; a different request under the same key is refused
//! `request_conflict`. A refusal is not remembered: after one, the next
//! request under that key, identical or not, runs afresh. This memory
//! lives in the process. After a restart, `move.run` relies on the mover's
//! own records: the identical request resumes a started move or answers a
//! finished one's saved reply, and a differing request for the same chats
//! is refused by the mover's own checks (`renumber_conflict`,
//! `session_already_moved`, `target_exists`).
//!
//! No call waits long: the work runs on its own task and its own store
//! connections, never on the ones that serve chats, and a call waits at most
//! [`WAIT`] for it before answering `{state: "running", retry_after_ms}`.
//!
//! While a check or a move runs, it holds both chat names in the gate
//! ([`crate::agent_data::gate`]), so another switch, an agent-data freeze
//! or an agent-data install of the same chat is refused while it runs. A
//! move's hold also stops every surface from serving either name, until
//! the mover's own `moving` and `moved` records, learned as a Setup learns
//! them, take over.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::wire::{self, Refusal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::Principal;
use tokio::sync::watch;

use crate::agent_data::gate::SwitchKind;
use crate::client::RunnerClient;
use crate::module::Module;
use crate::move_in::MoveRequest;
use crate::routing::Router;

pub mod list;

/// The internal service's id, as prefrontal targets it.
pub const SERVICE_ID: &str = "mc-harness-switch/v1";
/// Check, writing nothing, that a chat's memory can move.
pub const MOVE_CHECK: &str = "move.check";
/// Move a chat's memory. The point of no return.
pub const MOVE_RUN: &str = "move.run";
/// The operations the manifest declares for the service.
pub const OPS: [&str; 2] = [MOVE_CHECK, MOVE_RUN];

/// How long a call waits for its work before it answers `running`.
pub const WAIT: Duration = Duration::from_secs(5);
/// When a caller that got `running` should ask again.
pub const RETRY_AFTER_MS: u64 = 2_000;

/// Refusal codes of this service (the mover's own codes pass through).
pub const REQUEST_CONFLICT: &str = "request_conflict";
pub const NOT_CHECKED: &str = "not_checked";
pub const CHAT_HELD: &str = "chat_held";
pub const SESSION_UNKNOWN: &str = "session_unknown";
pub const MOVE_INCOMPLETE: &str = "move_incomplete";
pub const STORE_UNAVAILABLE: &str = "store_unavailable";
/// A mover error that names no code of its own.
pub const MOVE_FAILED: &str = "move_failed";

/// Whether the daemon-attested principal of a route may call this service:
/// prefrontal's module, by the same id this module calls prefrontal with.
pub fn admitted(principal: Option<&Principal>) -> bool {
    matches!(principal, Some(Principal::Reserved { module_id }) if module_id == crate::prefrontal::MODULE_ID)
}

/// The refusal at bind for every caller but prefrontal's module.
pub fn caller_forbidden() -> Refusal {
    Refusal::new(
        "caller_forbidden",
        format!(
            "Only reserved:{} may open an {SERVICE_ID} route to ck-mc.",
            crate::prefrontal::MODULE_ID
        ),
        None,
    )
}

/// A chat as the service names it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Chat {
    pub harness: String,
    pub session: String,
    pub runner: String,
}

impl Chat {
    pub fn session_ref(&self) -> SessionRef {
        SessionRef::new(
            self.runner.clone(),
            self.harness.clone(),
            self.session.clone(),
        )
    }
}

/// Which runner sealed the list, and so serves it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServedBy {
    /// The old chat's runner (Thalamus).
    Source,
    /// The new chat's runner (Model Runner).
    Destination,
}

/// The move list a request names by reference.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ListRef {
    pub id: String,
    /// The list's length in bytes.
    pub bytes: u64,
    /// The list's SHA-256, lowercase hex.
    pub sha256: String,
    /// How many messages the list carries, as the runner counted them.
    pub messages: u64,
    pub served_by: ServedBy,
}

/// The params of `move.check` and `move.run`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MoveParams {
    pub switch_id: String,
    pub source: Chat,
    pub destination: Chat,
    pub list: ListRef,
}

impl MoveParams {
    fn validate(&self) -> Result<(), Refusal> {
        let empty = [
            ("switch_id", &self.switch_id),
            ("source.harness", &self.source.harness),
            ("source.session", &self.source.session),
            ("source.runner", &self.source.runner),
            ("destination.harness", &self.destination.harness),
            ("destination.session", &self.destination.session),
            ("destination.runner", &self.destination.runner),
            ("list.id", &self.list.id),
        ]
        .into_iter()
        .find(|(_, value)| value.is_empty());
        if let Some((field, _)) = empty {
            return Err(Refusal::invalid_params(field, format!("{field} is empty")));
        }
        if self.switch_id.len() > 200 {
            return Err(Refusal::invalid_params(
                "switch_id",
                "switch_id is longer than 200 bytes",
            ));
        }
        let hex = self.list.sha256.len() == 64
            && self
                .list
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        if !hex {
            return Err(Refusal::invalid_params(
                "list.sha256",
                "list.sha256 must be 64 lowercase hex digits",
            ));
        }
        Ok(())
    }

    /// The chat whose runner serves the list.
    fn list_chat(&self) -> SessionRef {
        match self.list.served_by {
            ServedBy::Source => self.source.session_ref(),
            ServedBy::Destination => self.destination.session_ref(),
        }
    }

    /// Both chat names, by harness and session id: the rows a move
    /// rewrites belong to every runner of a name.
    fn names(&self) -> Vec<(String, String)> {
        let mut names = vec![(self.source.harness.clone(), self.source.session.clone())];
        let destination = (
            self.destination.harness.clone(),
            self.destination.session.clone(),
        );
        if destination != names[0] {
            names.push(destination);
        }
        names
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Op {
    Check,
    Run,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Self::Check => MOVE_CHECK,
            Self::Run => MOVE_RUN,
        }
    }
}

/// A finished operation's answer or refusal.
type Outcome = Result<Value, Refusal>;

/// What [`Switch::start`] leaves a call: the sender of the work's outcome,
/// when this call must run it, and what to do next.
type Started = (Option<watch::Sender<Option<Outcome>>>, Begin);

/// One operation's work for one switch id.
struct Work {
    /// The digest of the request that started it.
    digest: [u8; 32],
    /// The list checksum it was asked for, which `move.run` matches a
    /// check against.
    list_sha256: String,
    /// `None` while it runs.
    outcome: watch::Receiver<Option<Outcome>>,
}

impl Work {
    fn finished(&self) -> Option<Outcome> {
        self.outcome.borrow().clone()
    }

    /// The task ended without an answer (it panicked).
    fn lost(&self) -> bool {
        self.outcome.borrow().is_none() && self.outcome.has_changed().is_err()
    }
}

/// What an arriving call does.
enum Begin {
    /// The identical request finished with this answer.
    Answer(Value),
    /// The identical request is running: wait for it.
    Attach(watch::Receiver<Option<Outcome>>),
    /// Nothing usable is there: start the work.
    Start,
}

/// The service's work, by switch id and operation.
#[derive(Default)]
pub struct Switch {
    works: Mutex<HashMap<(String, Op), Work>>,
}

impl Switch {
    fn begin(&self, op: Op, params: &MoveParams, digest: [u8; 32]) -> Result<Begin, Refusal> {
        let works = self.works.lock().expect("harness switch works");
        let Some(work) = works.get(&(params.switch_id.clone(), op)) else {
            return Ok(Begin::Start);
        };
        // A refused (or lost) piece of work is not remembered: any request
        // under its key starts afresh.
        if matches!(work.finished(), Some(Err(_))) || work.lost() {
            return Ok(Begin::Start);
        }
        if work.digest != digest {
            return Err(Refusal::new(
                REQUEST_CONFLICT,
                format!(
                    "Switch {} already has a different {} request.",
                    params.switch_id,
                    op.name()
                ),
                None,
            ));
        }
        Ok(match work.finished() {
            Some(Ok(answer)) => Begin::Answer(answer),
            _ => Begin::Attach(work.outcome.clone()),
        })
    }

    /// Record the work `op` starts, unless an identical call recorded it
    /// first; the sender is returned only to the call that must run it.
    fn start(&self, op: Op, params: &MoveParams, digest: [u8; 32]) -> Result<Started, Refusal> {
        let mut works = self.works.lock().expect("harness switch works");
        let key = (params.switch_id.clone(), op);
        if let Some(work) = works
            .get(&key)
            .filter(|work| !matches!(work.finished(), Some(Err(_))) && !work.lost())
        {
            if work.digest != digest {
                return Err(Refusal::new(
                    REQUEST_CONFLICT,
                    format!(
                        "Switch {} already has a different {} request.",
                        params.switch_id,
                        op.name()
                    ),
                    None,
                ));
            }
            return Ok(match work.finished() {
                Some(Ok(answer)) => (None, Begin::Answer(answer)),
                _ => (None, Begin::Attach(work.outcome.clone())),
            });
        }
        let (sender, outcome) = watch::channel(None);
        works.insert(
            key,
            Work {
                digest,
                list_sha256: params.list.sha256.clone(),
                outcome: outcome.clone(),
            },
        );
        Ok((Some(sender), Begin::Attach(outcome)))
    }

    /// Whether this process answered `move.check` with `ok: true` for this
    /// switch id and list checksum.
    fn checked(&self, params: &MoveParams) -> bool {
        let works = self.works.lock().expect("harness switch works");
        works
            .get(&(params.switch_id.clone(), Op::Check))
            .is_some_and(|work| {
                work.list_sha256 == params.list.sha256
                    && matches!(work.finished(), Some(Ok(answer)) if answer["ok"] == true)
            })
    }
}

/// An answer as it goes on the wire: inside `{"result": …}`, the envelope
/// every module reply uses.
pub fn result_bytes(answer: &Value) -> Vec<u8> {
    serde_json::to_vec(&json!({ "result": answer })).expect("answers serialize")
}

/// One request on a bound `mc-harness-switch/v1` route: the answer, or a
/// refusal.
pub async fn handle<C>(module: &Module<C>, body: &[u8]) -> Result<Value, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let mut op_name = "unknown";
    let mut switch_id = None;
    let answer = async {
        let (method, params) = wire::decode(body)?;
        let op = match method.as_str() {
            MOVE_CHECK => Op::Check,
            MOVE_RUN => Op::Run,
            other => return Err(Refusal::unknown_method(other)),
        };
        op_name = op.name();
        let params: MoveParams = wire::params(params)?;
        params.validate()?;
        switch_id = Some(params.switch_id.clone());
        serve(module, op, params).await
    }
    .await;
    if let Err(refusal) = &answer {
        tracing::warn!(
            op = op_name,
            switch_id = switch_id.as_deref(),
            code = refusal.code.as_str(),
            "ck-mc: harness switch: request refused"
        );
    }
    answer
}

async fn serve<C>(module: &Module<C>, op: Op, params: MoveParams) -> Result<Value, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let digest: [u8; 32] =
        Sha256::digest(serde_json::to_vec(&(op.name(), &params)).expect("requests serialize"))
            .into();
    let switch = module.harness_switch();
    let outcome = match switch.begin(op, &params, digest)? {
        Begin::Answer(answer) => return Ok(answer),
        Begin::Attach(outcome) => outcome,
        Begin::Start => {
            // `move.run` is the point of no return: it runs only after this
            // process checked the same list, or to finish (or answer again)
            // a move the store already holds as started.
            if op == Op::Run
                && !switch.checked(&params)
                && !started_in_store(module, &params).await?
            {
                return Err(Refusal::new(
                    NOT_CHECKED,
                    format!(
                        "Switch {} has no successful move.check of this list here, and the store holds no move of these chats.",
                        params.switch_id
                    ),
                    None,
                ));
            }
            match switch.start(op, &params, digest)? {
                (Some(sender), Begin::Attach(outcome)) => {
                    let module = module.clone();
                    tokio::spawn(async move {
                        let outcome = match op {
                            Op::Check => check(&module, params).await,
                            Op::Run => run(&module, params).await,
                        };
                        let _ = sender.send(Some(outcome));
                    });
                    outcome
                }
                (_, Begin::Answer(answer)) => return Ok(answer),
                (_, Begin::Attach(outcome)) => outcome,
                (_, Begin::Start) => unreachable!("start never answers start"),
            }
        }
    };
    wait(outcome).await
}

/// The work's outcome, or `running` once [`WAIT`] has passed.
async fn wait(mut outcome: watch::Receiver<Option<Outcome>>) -> Result<Value, Refusal> {
    match tokio::time::timeout(WAIT, outcome.wait_for(Option::is_some)).await {
        Ok(Ok(finished)) => finished.clone().expect("waited for an outcome"),
        Ok(Err(_)) => Err(Refusal::new(
            "internal",
            "The work stopped without an answer; send the same request again.",
            None,
        )),
        Err(_) => Ok(json!({"state": "running", "retry_after_ms": RETRY_AFTER_MS})),
    }
}

fn store_unavailable() -> Refusal {
    Refusal::new(
        STORE_UNAVAILABLE,
        "This module has no context.db or sessions.db to move a chat in.",
        None,
    )
}

fn stopped(error: tokio::task::JoinError) -> Refusal {
    Refusal::new("internal", format!("The store work stopped: {error}"), None)
}

/// A read-only connection of the work's own.
fn read_only(path: &std::path::Path) -> Result<rusqlite::Connection, Refusal> {
    rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| Refusal::new(STORE_UNAVAILABLE, format!("context.db: {error}"), None))
}

/// The source chat's move record, when it names this move's destination:
/// the mover wrote it when the move started (`moving`) or finished
/// (`moved`).
fn move_record(
    conn: &rusqlite::Connection,
    source: &Chat,
    destination: &Chat,
) -> Result<Option<Value>, Refusal> {
    let record = crate::move_batches::record(
        conn,
        &crate::move_in::fence_key(&source.harness, &source.session),
    )
    .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
    Ok(record.filter(|record| {
        matches!(record["state"].as_str(), Some("moving" | "moved"))
            && record["source_runner_entries"] == true
            && record["runner"] == destination.runner.as_str()
            && record["harness"] == destination.harness.as_str()
            && record["session"] == destination.session.as_str()
    }))
}

/// Whether the store already holds this move as started or finished.
async fn started_in_store<C>(module: &Module<C>, params: &MoveParams) -> Result<bool, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let (context_db, _) = module.store_paths().ok_or_else(store_unavailable)?;
    let (source, destination) = (params.source.clone(), params.destination.clone());
    tokio::task::spawn_blocking(move || {
        let conn = read_only(&context_db)?;
        Ok(move_record(&conn, &source, &destination)?.is_some())
    })
    .await
    .map_err(stopped)?
}

/// Read the list by reference, check it and parse it.
async fn read_list<C>(module: &Module<C>, params: &MoveParams) -> Result<MoveRequest, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let bytes = list::read(module.runner_client(), &params.list_chat(), &params.list).await?;
    list::parse(&bytes, &params.source, &params.destination)
}

/// Hold both chat names for this operation, or refuse `chat_held`.
fn hold<C>(
    module: &Module<C>,
    params: &MoveParams,
    kind: SwitchKind,
) -> Result<crate::agent_data::gate::SwitchHoldGuard, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    module
        .journal()
        .hold_for_switch(&params.names(), kind, &params.destination.session_ref())
        .ok_or_else(|| {
            Refusal::new(
                CHAT_HELD,
                "Another move on this computer holds one of these chats; retry after it ends.",
                None,
            )
        })
}

/// `move.check`: read the list, hold both names, and report every obstacle
/// the mover would meet, writing nothing.
async fn check<C>(module: &Module<C>, params: MoveParams) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let started = Instant::now();
    let request = read_list(module, &params).await?;
    let _hold = hold(module, &params, SwitchKind::Check)?;
    let (context_db, sessions_db) = module.store_paths().ok_or_else(store_unavailable)?;
    let switch_id = params.switch_id.clone();
    let answer = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        before_store_work();
        let summaries = {
            let conn = read_only(&context_db)?;
            let summaries: u64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM compartments WHERE session_id = ?1 AND harness = ?2",
                    rusqlite::params![params.source.session, params.source.harness],
                    |row| crate::store::read_unsigned(row, 0),
                )
                .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error.to_string(), None))?;
            if summaries == 0 && move_record(&conn, &params.source, &params.destination)?.is_none()
            {
                return Err(Refusal::new(
                    SESSION_UNKNOWN,
                    format!(
                        "This module has no memory of chat {}/{}.",
                        params.source.harness, params.source.session
                    ),
                    None,
                ));
            }
            summaries
        };
        // The mover's read-only twin, on connections of its own that make
        // no startup writes.
        let db = crate::context_db::ContextDb::open_for_move(&context_db)
            .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
        let store = crate::store::Store::open_for_move(&sessions_db)
            .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
        let report = crate::move_in::inspect_runner_list(&db, &store, &request)
            .map_err(|error| Refusal::new(list::LIST_UNREADABLE, error, None))?;
        // The inspection names every kind of obstacle it looks for, with a
        // count; only those it found count.
        let obstacles: Vec<Value> = report
            .counts
            .iter()
            .filter(|(_, count)| **count > 0)
            .map(|(code, count)| json!({"code": code, "count": count}))
            .collect();
        Ok(if obstacles.is_empty() {
            let messages = request
                .messages
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|row| row.entry.is_some())
                .count();
            json!({"state": "done", "ok": true, "messages": messages, "summaries": summaries})
        } else {
            json!({"state": "done", "ok": false, "obstacles": obstacles})
        })
    })
    .await
    .map_err(stopped)??;
    tracing::info!(
        switch_id = %switch_id,
        ok = answer["ok"] == true,
        obstacles = answer["obstacles"].as_array().map_or(0, Vec::len),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "ck-mc: harness switch: move.check answered"
    );
    Ok(answer)
}

#[cfg(test)]
type BeforeStoreWork = Box<dyn FnOnce() + Send>;

/// A test's hook, run on the store work's own thread before a check's
/// inspection or a move's mover starts, while both names are held: it can
/// stop the work there, or set the mover's crash points, which are set per
/// thread.
#[cfg(test)]
pub(crate) static BEFORE_STORE_WORK: Mutex<Option<BeforeStoreWork>> = Mutex::new(None);

#[cfg(test)]
fn before_store_work() {
    let hook = BEFORE_STORE_WORK.lock().unwrap().take();
    if let Some(hook) = hook {
        hook();
    }
}

/// `move.run`: read the list again, hold both names, and run the mover on
/// exactly those bytes. Whatever the mover wrote is then learned as a
/// Setup learns it, before the hold ends.
async fn run<C>(module: &Module<C>, params: MoveParams) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let started = Instant::now();
    let request = read_list(module, &params).await?;
    let hold = hold(module, &params, SwitchKind::Run)?;
    let (context_db, sessions_db) = module.store_paths().ok_or_else(store_unavailable)?;
    let config = module.settings();
    let destination = params.destination.session_ref();
    let (moved, moves) = tokio::task::spawn_blocking(move || {
        let moved = (|| {
            // As `ck-mc move-in` does: an agent-data move on another computer
            // that holds either name refuses before any write.
            let from = request
                .source_harness
                .as_deref()
                .unwrap_or(&request.session.harness);
            let from_session = request
                .source_session
                .as_deref()
                .unwrap_or(&request.session.session);
            crate::agent_data::refuse_offline(
                &context_db,
                [
                    (
                        request.session.harness.as_str(),
                        request.session.session.as_str(),
                    ),
                    (from, from_session),
                ],
            )?;
            let (db, store) = if request.translates_ids() {
                (
                    crate::context_db::ContextDb::open_for_move(&context_db)?,
                    crate::store::Store::open_for_move(&sessions_db)?,
                )
            } else {
                (
                    crate::context_db::ContextDb::open(&context_db)?,
                    crate::store::Store::open(&sessions_db)?,
                )
            };
            #[cfg(test)]
            before_store_work();
            crate::move_in::move_in(db, &store, &config, &request)
        })();
        // The destination's fence names the whole move, as at its Setup.
        let moves = rusqlite::Connection::open_with_flags(
            &context_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| error.to_string())
        .and_then(|mut conn| crate::agent_data::gate::SetupMoves::read(&mut conn, &destination));
        (moved, moves)
    })
    .await
    .map_err(stopped)?;
    match moves {
        Ok(moves) => module.learn_local_moves(moves),
        Err(error) => tracing::warn!(
            switch_id = %params.switch_id,
            %error,
            "ck-mc: harness switch: could not read the move records after the mover returned"
        ),
    }
    drop(hold);
    let moved = moved.map_err(mover_refusal)?;
    tracing::info!(
        switch_id = %params.switch_id,
        source_advanced = moved.source_advanced,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "ck-mc: harness switch: move.run finished"
    );
    let mut answer = json!({
        "state": "done",
        "view": moved.view,
        "tag_checkpoint": moved.tag_checkpoint,
    });
    if moved.source_advanced {
        answer["source_advanced"] = true.into();
    }
    Ok(answer)
}

/// The mover's error line as a refusal: its own code first, and
/// `move_incomplete` with `rerun: true` for a move that started and did not
/// finish, as `ck-mc move-in` answers it.
fn mover_refusal(error: String) -> Refusal {
    if let Some(rest) = error.strip_prefix(crate::move_in::MOVE_INCOMPLETE) {
        return Refusal::new(
            MOVE_INCOMPLETE,
            rest.trim_start(),
            Some(json!({"rerun": true})),
        );
    }
    match error.split_once(':') {
        Some((code, rest))
            if !code.is_empty()
                && code
                    .bytes()
                    .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_')) =>
        {
            Refusal::new(code, rest.trim_start(), None)
        }
        _ => Refusal::new(MOVE_FAILED, error, None),
    }
}

#[cfg(test)]
mod tests;
