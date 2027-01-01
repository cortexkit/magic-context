//! `mc-harness-switch/v1`: the operations prefrontal calls on this module
//! when a person moves an agent's chat to another harness on the same computer.
//! Prefrontal runs the flow; this module checks that the chat's memory can
//! move (`move.check`) and moves it (`move.run`). Both run the same mover
//! as the operator's `ck-mc move-in`, unchanged, on a list the runner that
//! sealed it serves by reference ([`list`]).
//!
//! The route is admitted at bind only to prefrontal's module, by the
//! principal the daemon attests (see the transport's admission). Requests
//! are `{method, params}`; this service's answers travel as `{"result": …}`,
//! as the module's other internal services answer (app reads), and refusals
//! as error frames with a code. The list pages it reads from a runner
//! follow the rule `cortexkit-role-compaction` sets for the
//! `compaction-runner` route instead: the page is the reply body, bare.
//!
//! Repeating a call is safe. Each operation remembers its work for
//! `(switch_id, operation)` together with a digest of the request: the
//! identical request attaches to the work in flight or gets its finished
//! answer again; a different request under the same key is refused
//! `request_conflict`. A refusal is not remembered: after one, the next
//! request under that key, identical or not, runs afresh. A finished
//! `move.run` is not remembered either: the store holds its only copy, and
//! the identical request reads it there, in this process as after a
//! restart. Every call first asks what a first call asks (a retire, which
//! deletes a retired agent's chats; a moved chat whose new chat already
//! saved; another holder), and only then may memory answer it
//! ([`first_call_questions`]). This memory lives in the
//! process. After a restart, `move.run` relies on the mover's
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
//! ([`crate::agent_data::gate`], the in-memory list of chats a move holds),
//! so another switch, an agent-data freeze or an agent-data install of the
//! same chat is refused while it runs. A move's hold also stops Setup,
//! notices, rides, tool calls and app and context reads from serving either
//! name, until the mover's own `moving` and `moved` records take over. The
//! module loads those records into the gate the way a chat's Setup (the
//! runner's first call for a chat) does.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::wire::{self, Refusal};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::Principal;
use tokio::sync::watch;

use crate::agent_data::gate::{Retired, SwitchKind};
use crate::client::RunnerClient;
use crate::module::Module;
use crate::move_in::MoveList;
use crate::routing::Router;

pub mod list;
pub(crate) mod timing;
mod wrapup;
pub use wrapup::{hint_bytes, unwatch_bytes, watch_params, ChatParams, WrapupParams};
use wrapup::{serve_wrapup, summarizer_read};
pub(crate) use wrapup::{summarizer_subscribe, watch_loop};

/// The internal service's id, as prefrontal targets it.
pub const SERVICE_ID: &str = "mc-harness-switch/v1";
/// Check, writing nothing, that a chat's memory can move.
pub const MOVE_CHECK: &str = "move.check";
/// Move a chat's memory. The point of no return.
pub const MOVE_RUN: &str = "move.run";
/// Summarize everything up to the chat's newest message.
pub const WRAPUP_START: &str = "wrapup.start";
/// The chat's `summarizer` object, as the apps read it.
pub const SUMMARIZER_READ: &str = "summarizer.read";
/// One hint on the route for every change of that object.
pub const SUMMARIZER_WATCH: &str = "summarizer.watch";
/// Stop the hints of a `summarizer.watch` on this route.
pub const SUMMARIZER_UNWATCH: &str = "summarizer.unwatch";
/// The operations the manifest declares for the service.
pub const OPS: [&str; 6] = [
    MOVE_CHECK,
    MOVE_RUN,
    WRAPUP_START,
    SUMMARIZER_READ,
    SUMMARIZER_WATCH,
    SUMMARIZER_UNWATCH,
];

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

/// A chat as the service names it. Hashable so a map can key by the three
/// fields themselves: any of them may contain any character, so no joined
/// spelling of them tells two chats apart.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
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
    Wrapup,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Self::Check => MOVE_CHECK,
            Self::Run => MOVE_RUN,
            Self::Wrapup => WRAPUP_START,
        }
    }
}

/// A finished operation's answer or refusal.
type Outcome = Result<Value, Refusal>;

/// What [`Switch::start`] returns to its caller: the work's id and the
/// sender of its outcome when this call must run the work itself, and what
/// to do next.
type Started = (Option<(u64, watch::Sender<Option<Outcome>>)>, Begin);

/// At most this many service operations that read a list run at once; a
/// further one answers `busy` and reads nothing.
pub const MAX_READING: usize = 2;
/// Finished answers kept for a repeat: at most this many ...
pub const MAX_FINISHED: usize = 8;
/// ... and each for at most this long. A check whose answer was let go runs
/// again. (A finished move is never kept: the store answers its repeat.)
pub const FINISHED_FOR: Duration = Duration::from_secs(10 * 60);
/// The refusal for an operation over [`MAX_READING`].
pub const BUSY: &str = "busy";

/// One operation's work for one switch id.
struct Work {
    /// Tells this piece of work from a later one under the same key.
    id: u64,
    /// The digest of the request that started it.
    digest: [u8; 32],
    /// The list checksum it was asked for, which `move.run` matches a
    /// check against.
    list_sha256: String,
    /// `None` while it runs.
    outcome: watch::Receiver<Option<Outcome>>,
    /// When it finished with an answer.
    finished_at: Option<tokio::time::Instant>,
}

impl Work {
    fn answer(&self) -> Option<Value> {
        match &*self.outcome.borrow() {
            Some(Ok(answer)) => Some(answer.clone()),
            _ => None,
        }
    }

    /// Its task ended without an answer (it panicked), or it was refused:
    /// nothing to remember.
    fn spent(&self) -> bool {
        match &*self.outcome.borrow() {
            Some(Err(_)) => true,
            Some(Ok(_)) => false,
            None => self.outcome.has_changed().is_err(),
        }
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
pub struct Switch {
    works: Mutex<HashMap<(String, Op), Work>>,
    reading: std::sync::Arc<tokio::sync::Semaphore>,
    ids: std::sync::atomic::AtomicU64,
    /// Records refused moves could not take back, by the token of the
    /// sticky hold each left.
    cleanups: Mutex<HashMap<u64, Cleanup>>,
}

impl Default for Switch {
    fn default() -> Self {
        Self {
            works: Mutex::default(),
            reading: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_READING)),
            ids: std::sync::atomic::AtomicU64::new(1),
            cleanups: Mutex::default(),
        }
    }
}

fn conflict(switch_id: &str, op: Op) -> Refusal {
    Refusal::new(
        REQUEST_CONFLICT,
        format!(
            "Switch {switch_id} already has a different {} request.",
            op.name()
        ),
        None,
    )
}

impl Switch {
    /// Let go of spent work, of answers older than [`FINISHED_FOR`], and of
    /// the oldest answers over [`MAX_FINISHED`].
    fn prune(works: &mut HashMap<(String, Op), Work>) {
        let now = tokio::time::Instant::now();
        works.retain(|_, work| {
            !work.spent()
                && work
                    .finished_at
                    .is_none_or(|at| now.duration_since(at) < FINISHED_FOR)
        });
        let mut finished: Vec<_> = works
            .iter()
            .filter_map(|(key, work)| work.finished_at.map(|at| (at, key.clone())))
            .collect();
        if finished.len() > MAX_FINISHED {
            finished.sort_by_key(|(at, _)| *at);
            for (_, key) in finished.drain(..finished.len() - MAX_FINISHED) {
                works.remove(&key);
            }
        }
    }

    /// What a call finds under its key: an answer, work to attach to, a
    /// conflict, or nothing.
    fn find(
        works: &HashMap<(String, Op), Work>,
        op: Op,
        switch_id: &str,
        digest: [u8; 32],
    ) -> Result<Begin, Refusal> {
        let Some(work) = works.get(&(switch_id.to_owned(), op)) else {
            return Ok(Begin::Start);
        };
        if work.digest != digest {
            return Err(conflict(switch_id, op));
        }
        Ok(match work.answer() {
            Some(answer) => Begin::Answer(answer),
            None => Begin::Attach(work.outcome.clone()),
        })
    }

    /// The id of the work recorded under this call's key (switch id and
    /// operation), if any: its holds belong to this key, not to another
    /// operation ([`first_call_questions`]). A request that differs from
    /// that work's is then refused `request_conflict`, not `chat_held`.
    fn own_work(&self, op: Op, switch_id: &str) -> Option<u64> {
        let works = self.works.lock().expect("harness switch works");
        works.get(&(switch_id.to_owned(), op)).map(|work| work.id)
    }

    fn begin(&self, op: Op, switch_id: &str, digest: [u8; 32]) -> Result<Begin, Refusal> {
        let mut works = self.works.lock().expect("harness switch works");
        Self::prune(&mut works);
        Self::find(&works, op, switch_id, digest)
    }

    /// Record the work `op` starts, unless an identical call recorded it
    /// first. Only the call that must run it gets its id and sender.
    /// `list_sha256` is the list a move operation names (empty for
    /// `wrapup.start`, which names none).
    fn start(
        &self,
        op: Op,
        switch_id: &str,
        list_sha256: &str,
        digest: [u8; 32],
    ) -> Result<Started, Refusal> {
        let mut works = self.works.lock().expect("harness switch works");
        Self::prune(&mut works);
        match Self::find(&works, op, switch_id, digest)? {
            Begin::Start => {}
            found => return Ok((None, found)),
        }
        let id = self.ids.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (sender, outcome) = watch::channel(None);
        works.insert(
            (switch_id.to_owned(), op),
            Work {
                id,
                digest,
                list_sha256: list_sha256.to_owned(),
                outcome: outcome.clone(),
                finished_at: None,
            },
        );
        Ok((Some((id, sender)), Begin::Attach(outcome)))
    }

    /// The work `id` under `key` ended with `outcome`; called before the
    /// outcome is handed out, so what is remembered is true at the instant
    /// a caller has it. Only a passed check and an answered wrap-up are
    /// kept (as [`Switch::prune`] allows):
    /// - a finished `move.run` is let go whatever it answered: the store
    ///   keeps the only copy of a finished move's answer, and the move's
    ///   saved reply ends when the new chat first saves, so an answer held
    ///   here could outlive it;
    /// - a check that did not pass (`ok: false`) is let go: its answer rests
    ///   on store facts step 2 does not ask (the summaries, a free new
    ///   chat), so a repeat checks again. A passed check is kept because
    ///   `move.run` needs the pass; it is a replay of the pass, and
    ///   `move.run` asks everything again itself;
    /// - a refusal is let go.
    fn settle(&self, key: &(String, Op), id: u64, outcome: &Outcome) {
        let mut works = self.works.lock().expect("harness switch works");
        if let Some(work) = works.get_mut(key).filter(|work| work.id == id) {
            let keep = match (key.1, outcome) {
                (Op::Run, _) | (_, Err(_)) => false,
                (Op::Check, Ok(answer)) => answer["ok"] == true,
                (Op::Wrapup, Ok(_)) => true,
            };
            if keep {
                work.finished_at = Some(tokio::time::Instant::now());
            } else {
                works.remove(key);
            }
        }
        Self::prune(&mut works);
    }

    /// Whether this process answered `move.check` with `ok: true` for this
    /// switch id and list checksum, and still remembers it.
    fn checked(&self, params: &MoveParams) -> bool {
        let works = self.works.lock().expect("harness switch works");
        works
            .get(&(params.switch_id.clone(), Op::Check))
            .is_some_and(|work| {
                work.list_sha256 == params.list.sha256
                    && work.answer().is_some_and(|answer| answer["ok"] == true)
            })
    }

    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.works.lock().expect("harness switch works").len()
    }

    /// Whether any work of the operation named `op` is remembered.
    #[cfg(test)]
    fn remembers(&self, op: &str) -> bool {
        self.works
            .lock()
            .expect("harness switch works")
            .keys()
            .any(|(_, kind)| kind.name() == op)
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
            WRAPUP_START => {
                op_name = WRAPUP_START;
                let params: WrapupParams = wire::params(params)?;
                params.validate()?;
                switch_id = Some(params.switch_id.clone());
                return serve_wrapup(module, params).await;
            }
            SUMMARIZER_READ => {
                op_name = SUMMARIZER_READ;
                let params: ChatParams = wire::params(params)?;
                params.validate()?;
                return summarizer_read(module, &params.chat).await;
            }
            // Watching streams hints on the route, which the transport
            // serves ([`watch_params`]); it never reaches this answer.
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
    // Step 2 before memory: whatever this process remembers for the key
    // is returned, or attached to, only once the questions a first call
    // asks pass now.
    let own = switch.own_work(op, &params.switch_id);
    first_call_questions(
        module,
        Asking::Move {
            params: &params,
            own,
        },
    )
    .await?;
    // No await may come between step 2's last look and this answer.
    let outcome = match switch.begin(op, &params.switch_id, digest)? {
        Begin::Answer(answer) => return Ok(answer),
        Begin::Attach(outcome) => outcome,
        Begin::Start => {
            let names = params.names();
            // A repeat of a move this service finished for this very list
            // is answered from the store's saved reply without a hold or
            // the chats' workers. Older records may need the list again.
            if op == Op::Run {
                if let Some(answer) = stored_answer(module, &params).await? {
                    // The store read awaited: the gate is looked at again.
                    // A work under this call's own key that started
                    // meanwhile is the call's own.
                    last_look(module, &names, switch.own_work(op, &params.switch_id))?;
                    return Ok(answer);
                }
            }
            // `move.run` is the point of no return: it runs only after this
            // process checked the same list, or to finish (or answer again)
            // a move the store holds as started by this service for this
            // very list.
            if op == Op::Run && !switch.checked(&params) {
                let standing = store_standing(module, &params).await?;
                if let Some(refusal) = standing.refusal(&params) {
                    return Err(refusal);
                }
                if standing == Standing::Unstarted {
                    return Err(Refusal::new(
                        NOT_CHECKED,
                        format!(
                            "Switch {} has no successful move.check of this list here, and the store holds no move of these chats.",
                            params.switch_id
                        ),
                        None,
                    ));
                }
            }
            let permit = try_read(switch)?;
            match switch.start(op, &params.switch_id, &params.list.sha256, digest)? {
                (Some((id, sender)), Begin::Attach(outcome)) => {
                    let module = module.clone();
                    let key = (params.switch_id.clone(), op);
                    tokio::spawn(async move {
                        let outcome = match op {
                            Op::Check => check(&module, params, id).await,
                            Op::Run => run(&module, params, id).await,
                            Op::Wrapup => unreachable!("wrapup.start is served by serve_wrapup"),
                        };
                        drop(permit);
                        // The work's entry is settled before its outcome is
                        // handed out, so what the memory keeps is already
                        // true at the instant a caller has the outcome. The
                        // callers that wait hold their own receivers.
                        module.harness_switch().settle(&key, id, &outcome);
                        let _ = sender.send(Some(outcome));
                        #[cfg(test)]
                        run_hook(&AFTER_ANSWER);
                    });
                    // Force the timeout reply on the first call even if
                    // another runtime thread has already finished the work.
                    #[cfg(test)]
                    if zero_wait() {
                        tests::capture_outcome(&outcome);
                        return Ok(tests::running());
                    }
                    outcome
                }
                // An identical call started the work meanwhile. For
                // `move.run`, whose store reads above awaited, the gate is
                // looked at again before the memory may answer; that work's
                // hold is this call's own. (A work this call starts asks
                // the gate itself when it takes its hold.)
                (_, found) if op == Op::Run => {
                    last_look(module, &names, switch.own_work(op, &params.switch_id))?;
                    match found {
                        Begin::Answer(answer) => return Ok(answer),
                        Begin::Attach(outcome) => outcome,
                        Begin::Start => unreachable!("start never answers start"),
                    }
                }
                (_, Begin::Answer(answer)) => return Ok(answer),
                (_, Begin::Attach(outcome)) => outcome,
                (_, Begin::Start) => unreachable!("start never answers start"),
            }
        }
    };
    wait(outcome).await
}
/// Exercise the caller's retry path without relying on the worker's speed.
#[cfg(test)]
fn zero_wait() -> bool {
    static ZERO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ZERO.get_or_init(|| std::env::var_os("MC_TEST_HARNESS_SWITCH_ZERO_WAIT").is_some())
}

/// The work's outcome, or `running` once [`WAIT`] has passed.
async fn wait(mut outcome: watch::Receiver<Option<Outcome>>) -> Result<Value, Refusal> {
    #[cfg(test)]
    tests::capture_outcome(&outcome);
    let window = WAIT;
    #[cfg(test)]
    let window = if zero_wait() { Duration::ZERO } else { window };
    match tokio::time::timeout(window, outcome.wait_for(Option::is_some)).await {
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
        "This module has no mc.db or sessions.db to move a chat in.",
        None,
    )
}

/// A store task that stopped without an answer (it panicked). Fixed
/// wording: the panic's own text never reaches the caller.
fn stopped(_: tokio::task::JoinError) -> Refusal {
    Refusal::new(
        "internal",
        "The store work stopped before it answered; send the same request again.",
        None,
    )
}

/// A move that started and did not finish in this attempt: the identical
/// call finishes it. Also the answer when the mover's records could not be
/// read after it stopped, because repeating is safe in both cases.
fn incomplete() -> Refusal {
    Refusal::new(
        MOVE_INCOMPLETE,
        "The move started and did not finish; send the same request again to finish it.",
        Some(json!({"rerun": true})),
    )
}

/// A read-only connection of the work's own.
fn read_only(path: &std::path::Path) -> Result<rusqlite::Connection, Refusal> {
    rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| Refusal::new(STORE_UNAVAILABLE, format!("mc.db: {error}"), None))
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

/// The start of the key of the service's own record of a move it started,
/// in mc.db's `schema_migrations_meta`, beside the mover's records.
pub use crate::metadata_keys::harness_switch::RECORD_PREFIX;

/// The key of the service's record for the old chat `harness`/`session`,
/// spelled as the mover's own key for that chat
/// ([`crate::move_in::fence_key`]), so one exact-key lookup finds both.
pub fn record_key(harness: &str, session: &str) -> String {
    format!("{RECORD_PREFIX}{harness}:{session}")
}

/// The only version of [`ServiceRecord`] this build writes and treats as
/// its own.
const RECORD_VERSION: u32 = 1;

/// What the service records, before the mover starts, about a move it
/// starts: the new chat and the whole list's SHA-256. The mover's own
/// records compare only the message rows; this ties a started or finished
/// move to every field of its list. No chat text.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct ServiceRecord {
    version: u32,
    to: Chat,
    list_sha256: String,
    /// The checksum the mover keeps of the list's messages
    /// (`Numbering::runner_checksum`), so a repeat of the finished move can
    /// be answered from the store without the list ([`stored_reply`]): the
    /// mover's progress record holds the same checksum only when it moved
    /// this list's messages. If absent, replay verifies the checksum against
    /// the sealed list. Older builds ignore this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    messages_checksum: Option<String>,
    /// The greater of the request floor and the highest destination tag in
    /// the verified list. Older records need the list to recover this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    list_tag_floor: Option<u64>,
}

/// How the store stands on a move of the request's chats.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    /// No mover record names this move: nothing has started.
    Unstarted,
    /// The mover's record exists and the service's record names this list:
    /// resume it, or answer its saved reply.
    Ours,
    /// The mover's record exists and the service's record names another
    /// list.
    OtherList,
    /// The mover's record exists and the service has no record: the
    /// operator's command started it, and only that command finishes it.
    Outside { finished: bool },
}

impl Standing {
    fn read(conn: &rusqlite::Connection, params: &MoveParams) -> Result<Self, Refusal> {
        let Some(mover) = move_record(conn, &params.source, &params.destination)? else {
            return Ok(Self::Unstarted);
        };
        let ours = crate::move_batches::record(
            conn,
            &record_key(&params.source.harness, &params.source.session),
        )
        .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?
        .and_then(|value| serde_json::from_value::<ServiceRecord>(value).ok())
        // A record of another version was written by a build this one does
        // not know (a rollback from a newer one): never this service's.
        .filter(|ours| ours.version == RECORD_VERSION);
        Ok(match ours {
            Some(ours)
                if ours.list_sha256 == params.list.sha256 && ours.to == params.destination =>
            {
                Self::Ours
            }
            Some(ours) if ours.to == params.destination => Self::OtherList,
            // A service record naming another chat than the one the mover's
            // record names (or none) is a stale claim: a process that died
            // before the mover's first write left it, and nothing moved
            // under it. The move the store holds was made outside the
            // service.
            _ => Self::Outside {
                finished: mover["state"] == "moved",
            },
        })
    }

    /// The refusal for a move this request may not touch.
    fn refusal(&self, params: &MoveParams) -> Option<Refusal> {
        let chats = format!(
            "{}/{} to {}/{}",
            params.source.harness,
            params.source.session,
            params.destination.harness,
            params.destination.session
        );
        match self {
            Self::Unstarted | Self::Ours => None,
            Self::OtherList => Some(Refusal::new(
                REQUEST_CONFLICT,
                format!("The store holds the move of {chats} for another list."),
                Some(json!({"cause": "another_list"})),
            )),
            Self::Outside { finished: true } => Some(Refusal::new(
                "session_already_moved",
                format!("The move of {chats} was made outside this service."),
                Some(json!({"moved_to": params.destination})),
            )),
            Self::Outside { finished: false } => Some(Refusal::new(
                CHAT_HELD,
                format!("The move of {chats} was started outside this service; the command that started it finishes it."),
                Some(json!({"cause": "started_outside_service"})),
            )),
        }
    }
}

/// How the store stands on the request's move, read on a connection of
/// the work's own.
async fn store_standing<C>(module: &Module<C>, params: &MoveParams) -> Result<Standing, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let (context_db, _) = module.store_paths().ok_or_else(store_unavailable)?;
    let params = params.clone();
    tokio::task::spawn_blocking(move || Standing::read(&read_only(&context_db)?, &params))
        .await
        .map_err(stopped)?
}

/// Share the list reader limit between new work and finished-move replays.
fn try_read(switch: &Switch) -> Result<tokio::sync::OwnedSemaphorePermit, Refusal> {
    std::sync::Arc::clone(&switch.reading)
        .try_acquire_owned()
        .map_err(|_| {
            Refusal::new(
                BUSY,
                format!("{MAX_READING} harness switch operations are already running here; retry shortly."),
                Some(json!({"retry_after_ms": RETRY_AFTER_MS})),
            )
        })
}

/// Read the list by reference, check it and parse it.
async fn read_list<C>(module: &Module<C>, params: &MoveParams) -> Result<MoveList, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let runner = module.runner_client();
    let chat = params.list_chat();
    let bytes = match list::read(runner, &chat, &params.list).await {
        // A runner can refuse a chat that has not started yet, and at this
        // point the new chat never has. When the same runner holds the old
        // chat too, that chat's route serves the same list. The list's
        // length and checksum are checked on either route.
        Err(refusal)
            if refusal.code == list::LIST_FORBIDDEN
                && params.list.served_by == ServedBy::Destination
                && params.source.runner == params.destination.runner =>
        {
            list::read(runner, &params.source.session_ref(), &params.list).await?
        }
        read => read?,
    };
    let list = list::parse(&bytes, &params.source, &params.destination)?;
    let memories = module
        .memories_of(&params.source.session_ref())
        .await
        .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
    Ok(list.with_source_memories(memories))
}

/// Hold both chat names for this operation, or refuse `chat_held`. A
/// sticky hold on either name (a move whose records could not be read) is
/// settled first ([`settle_sticky`]). `owner` is the work taking the hold.
pub(crate) async fn hold<C>(
    module: &Module<C>,
    params: &MoveParams,
    kind: SwitchKind,
    owner: u64,
) -> Result<crate::agent_data::gate::SwitchHoldGuard, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    refuse_retired(module, &params.names()).await?;
    settle_sticky(module, &params.names()).await?;
    module
        .journal()
        .hold_for_switch_by(
            &params.names(),
            kind,
            &params.destination.session_ref(),
            Some(owner),
        )
        .ok_or_else(held_by_another)
}

/// The refusal for a chat another operation of this module holds.
fn held_by_another() -> Refusal {
    Refusal::new(
        CHAT_HELD,
        "Another move on this computer holds one of these chats; retry after it ends.",
        None,
    )
}

/// What an operation names, for [`first_call_questions`].
pub(super) enum Asking<'a> {
    /// `move.check` or `move.run`; `own` is the work recorded under the
    /// call's key, whose hold is not another operation's.
    Move {
        params: &'a MoveParams,
        own: Option<u64>,
    },
    /// `wrapup.start`, which takes no hold.
    Wrapup { chat: &'a Chat },
}

/// Step 2 of every operation of this service: the questions a first call
/// asks before it starts, asked again by every call after its request is
/// validated and before it may get a remembered answer or attach to work
/// in flight. A refusal here is the answer, so the service's memory never
/// answers what the store and the gates refuse now:
/// - either chat closed by a retire of its agent, or held while one decides
///   ([`refuse_retired`]);
/// - a sticky hold on either chat is settled, as a first call settles it
///   ([`settle_sticky`]);
/// - for a move, the old chat moved and the new chat no longer holds the
///   move's saved reply (its first save dropped it, or the old chat moved
///   elsewhere): [`refuse_advanced`];
/// - either chat held by another operation of this module: another
///   switch's check or move, or an install from another computer. The hold
///   of the work recorded under the call's own key is not another's;
/// - for a move, the agent-data journal's word for either chat (released
///   to another computer, archived);
/// - for `wrapup.start`, the gate's own word for its chat (moving, moved).
///
/// For a move the in-memory questions (retire, other holders, the
/// journal's word) are asked again last ([`last_look`]), after the store
/// reads, so the caller's next statement asks its memory with no await in
/// between.
///
/// Every read here is a point lookup on connections of its own, or the
/// in-memory journal and gate; none holds a lock a serving path waits on
/// beyond that.
pub(super) async fn first_call_questions<C>(
    module: &Module<C>,
    asking: Asking<'_>,
) -> Result<(), Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    match asking {
        Asking::Move { params, own } => {
            let names = params.names();
            refuse_retired(module, &names).await?;
            #[cfg(test)]
            run_hook(&AFTER_RETIRE_LOOK);
            // A sticky hold is settled before anything else is answered:
            // only a read of the mover's records ends one.
            settle_sticky(module, &names).await?;
            refuse_advanced(module, params).await?;
            // The in-memory questions come last, after every await of this
            // step: the caller asks the memory on its very next statement,
            // so nothing set in the gate can land between this look and
            // that answer.
            last_look(module, &names, own)?;
        }
        Asking::Wrapup { chat } => {
            let key = chat.session_ref();
            let names = [(key.harness.clone(), key.session.clone())];
            refuse_retired(module, &names).await?;
            if module.journal().held_against_switch(&names) {
                return Err(Refusal::new(
                    CHAT_HELD,
                    "Another move holds this chat; retry after it ends.",
                    None,
                ));
            }
            module
                .journal()
                .gate()
                .check(&key)
                .map_err(|gated| gated.refusal())?;
        }
    }
    Ok(())
}

/// The last of step 2's questions for a move operation, asked in memory
/// after its store reads, with no await between them and the caller's
/// [`Switch::begin`] (or [`Switch::start`]). A retire in this process sets
/// the gate before it deletes anything, so one that lands during the store
/// reads is met here. For both chats:
/// - a retire holds the chat id ([`retire_refusal`]);
/// - another operation of this module holds the chat (another switch's
///   check or move, an install from another computer, or a journal that
///   can't be read): `chat_held`. The hold of the work `own` is the call's
///   own;
/// - the agent-data journal's word for it: released to another computer or
///   archived, `session_moved` as every runner surface refuses it.
///
/// The gate's whole word ([`crate::agent_data::Gate::check`]) is not asked:
/// its local-move words (an old chat that is moving or moved away) are the
/// states `move.run` resumes or answers from the store, and it refuses any
/// running move's hold, the call's own included.
fn last_look<C>(
    module: &Module<C>,
    names: &[(String, String)],
    own: Option<u64>,
) -> Result<(), Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let journal = module.journal();
    let gate = journal.gate();
    for (_, session) in names {
        if let Some(state) = gate.retired(session) {
            return Err(retire_refusal(session, state));
        }
    }
    if journal.held_against_switch_except(names, own) {
        return Err(held_by_another());
    }
    for (harness, session) in names {
        gate.check_journal_any_runner(harness, session)
            .map_err(|gated| gated.refusal())?;
    }
    Ok(())
}

/// The mover's refusal of a move whose old chat already moved and whose new
/// chat no longer holds the move's saved reply (it was dropped by the new
/// chat's first save, or the old chat moved elsewhere): its view would be
/// stale. In the mover's own words, naming where the old chat went.
async fn refuse_advanced<C>(module: &Module<C>, params: &MoveParams) -> Result<(), Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let Some((context_db, sessions_db)) = module.store_paths() else {
        return Ok(());
    };
    let source = params.source.clone();
    let destination = params.destination.clone();
    tokio::task::spawn_blocking(move || {
        let conn = read_only(&context_db)?;
        let fence = crate::move_batches::record(
            &conn,
            &crate::move_in::fence_key(&source.harness, &source.session),
        )
        .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
        // A finished move leaves a `moved` record at both chats' keys: at
        // the old chat's it names the new chat, and at the new chat's it
        // names the new chat itself. Only the first is an outgoing move; a
        // chat that was moved into may be moved on (the gate's own test of
        // a chat that moved away, `SetupMoves::local_hold`).
        let Some(fence) = fence.filter(|fence| {
            fence["state"] == "moved"
                && (fence["harness"].as_str() != Some(source.harness.as_str())
                    || fence["session"].as_str() != Some(source.session.as_str()))
        }) else {
            return Ok(());
        };
        if saved_move_reply(&sessions_db, &destination)?.is_some() {
            return Ok(());
        }
        let mut refusal = Refusal::new(
            "session_already_moved",
            format!("{} already has an outgoing move", source.session),
            None,
        );
        if fence["runner"].is_string()
            && fence["harness"].is_string()
            && fence["session"].is_string()
        {
            refusal.detail = Some(json!({"moved_to": {
                "runner": fence["runner"],
                "harness": fence["harness"],
                "session": fence["session"],
            }}));
        }
        Err(refusal)
    })
    .await
    .map_err(stopped)?
}

/// The move reply saved with `chat`'s state, read as the mover reads it
/// ([`crate::store::Store::peek_state`]), on a read-only connection of its
/// own. `None` when the chat has no state or its state holds no reply.
fn saved_move_reply(
    sessions_db: &std::path::Path,
    chat: &Chat,
) -> Result<Option<crate::store::MoveReplyReceipt>, Refusal> {
    let conn = read_only(sessions_db)?;
    let state =
        crate::store::LoadError::kept(crate::store::saved_state::read(&conn, &chat.session_ref()))
            .map_err(|fault| Refusal::new(STORE_UNAVAILABLE, fault.why, None))?;
    Ok(state.and_then(|state| state.move_reply))
}

/// Replay a finished move without taking a hold or touching either chat's
/// worker. Reread the sealed list only when the stored move predates the
/// fields needed to verify the reply and recover its checkpoint.
async fn stored_answer<C>(module: &Module<C>, params: &MoveParams) -> Result<Option<Value>, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let Some((context_db, sessions_db)) = module.store_paths() else {
        return Ok(None);
    };
    let read = |list: Option<MoveList>| {
        let context_db = context_db.clone();
        let sessions_db = sessions_db.clone();
        let params = params.clone();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            run_hook(&DURING_STORED_READ);
            stored_reply(&context_db, &sessions_db, &params, list.as_ref())
        })
    };
    let reply = match read(None).await.map_err(stopped)?? {
        Some(StoredMoveReply::NeedsList) => {
            let _permit = try_read(module.harness_switch())?;
            let list = read_list(module, params).await?;
            // Revalidate the receipt: the destination may have advanced
            // while the list was being fetched.
            read(Some(list)).await.map_err(stopped)??
        }
        reply => reply,
    };
    Ok(match reply {
        Some(StoredMoveReply::Ready(reply)) => Some(run_answer(&reply)),
        _ => None,
    })
}

enum StoredMoveReply {
    Ready(Box<crate::move_in::Moved>),
    NeedsList,
}

/// [`stored_answer`]'s read: the mover's reply as it would answer it.
fn stored_reply(
    context_db: &std::path::Path,
    sessions_db: &std::path::Path,
    params: &MoveParams,
    list: Option<&MoveList>,
) -> Result<Option<StoredMoveReply>, Refusal> {
    #[cfg(test)]
    if NO_STORED_ANSWER.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(None);
    }
    let conn = read_only(context_db)?;
    let record = |key: &str| {
        crate::move_batches::record(&conn, key)
            .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))
    };
    let (source, target) = (&params.source, &params.destination);
    // This service's record of this move, for this very list, with the
    // checksum of the messages it gave the mover.
    let Some(service) = record(&record_key(&source.harness, &source.session))?
        .and_then(|value| serde_json::from_value::<ServiceRecord>(value).ok())
        .filter(|ours| {
            ours.version == RECORD_VERSION
                && ours.to == *target
                && ours.list_sha256 == params.list.sha256
        })
    else {
        return Ok(None);
    };
    // From here on, the mover's test of a finished move.
    let Some(fence) =
        record(&crate::move_in::fence_key(&source.harness, &source.session))?.filter(|fence| {
            fence["state"] == "moved"
                && fence["source_runner_entries"] == true
                && fence["source_harness"] == source.harness.as_str()
                && fence["source_session"] == source.session.as_str()
                && fence["runner"] == target.runner.as_str()
                && fence["harness"] == target.harness.as_str()
                && fence["session"] == target.session.as_str()
        })
    else {
        return Ok(None);
    };
    let mut final_destination = fence.clone();
    let late = final_destination
        .as_object_mut()
        .and_then(|object| object.remove("late_source"));
    if record(&crate::move_in::fence_key(&target.harness, &target.session))?.as_ref()
        != Some(&final_destination)
    {
        return Ok(None);
    }
    let Some(progress) = record(&crate::move_in::runner_progress_key(
        &source.harness,
        &source.session,
    ))?
    else {
        return Ok(None);
    };
    if progress["state"] != "done" || progress["target"] != json!(target.session_ref()) {
        return Ok(None);
    }
    let Some(receipt) = saved_move_reply(sessions_db, target)? else {
        return Ok(None);
    };
    // The service binds the reply to the sealed list. Its message checksum
    // also has to agree with the mover's progress record and receipt.
    if progress["checksum"] != receipt.checksum
        || service
            .messages_checksum
            .as_ref()
            .is_some_and(|checksum| *checksum != receipt.checksum)
    {
        return Ok(None);
    }
    let Ok(mut reply) = serde_json::from_str::<crate::move_in::Moved>(&receipt.reply) else {
        return Ok(None);
    };
    if json!(reply.view.version) != fence["view_version"]
        || json!(reply.view.checksum) != fence["view_checksum"]
    {
        return Ok(None);
    }
    if let Some(late) = late {
        let Ok(late) = serde_json::from_value::<LateSource>(late) else {
            return Ok(None);
        };
        reply.late_source_rows = late.rows;
        reply.source_advanced = late.advanced;
    }
    let list_tag_floor = match list {
        Some(list) => {
            if list.messages_checksum() != Some(receipt.checksum) {
                return Ok(None);
            }
            list.list_tag_floor()
        }
        None => match (service.messages_checksum, service.list_tag_floor) {
            (Some(_), Some(floor)) => floor,
            _ => return Ok(Some(StoredMoveReply::NeedsList)),
        },
    };
    // A move with closed history answers the list's own number, which was
    // checked against the chat's tags. They stay under its storage name, so
    // nothing under the new name could raise it.
    if reply.closed.is_none() {
        let (stored_floor, _) = crate::move_in::tag_floor(&conn, &target.harness, &target.session)
            .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
        reply.tag_checkpoint = reply.tag_checkpoint.max(stored_floor).max(list_tag_floor);
    }
    Ok(Some(StoredMoveReply::Ready(Box::new(reply))))
}

/// The mover's record of rows the old chat got while it moved, as the
/// mover attaches it to its saved reply.
#[derive(Deserialize)]
struct LateSource {
    #[serde(default)]
    rows: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    advanced: bool,
}

/// Turn every finished-move repeat into the full path, so a test can
/// compare [`stored_answer`] with what the full path answers.
#[cfg(test)]
pub(crate) static NO_STORED_ANSWER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `move.run`'s answer for the mover's reply.
fn run_answer(moved: &crate::move_in::Moved) -> Value {
    let mut answer = json!({
        "state": "done",
        "view": moved.view,
        "tag_checkpoint": moved.tag_checkpoint,
    });
    if moved.source_advanced {
        answer["source_advanced"] = true.into();
    }
    if let Some(stats) = moved.closed {
        answer["edits_carried"] = stats.edits_carried.into();
        answer["originals_restored"] = stats.originals_restored.into();
        answer["prompt_tokens"] = stats.prompt_tokens.into();
    }
    answer
}

/// The refusal for a chat id a retire of its agent closed: the word an
/// operator's `ck-mc move-in` gets for it.
pub const SESSION_RETIRED: &str = "session_retired";

/// Refuse, before any hold is taken or anything written, a chat whose id a
/// retire of its agent holds: `session_retired` once the retire is deleting
/// it, deleted it or parked its delete (stopped retrying a delete that kept
/// failing, with the chat left closed), as this process's gate knows it or
/// as the store records it (a retire of an earlier process); `chat_held`
/// (`retire_deciding`) while a retire decides whether to delete it, which
/// ends within that retire round (one pass over Entorhinal's list of
/// retired agents' chats), and `chat_held` (`erasing`) while an erase of the
/// chat itself runs, which ends with that erase attempt.
/// A retire that starts after this look is ordered against the hold itself
/// ([`crate::agent_data::Journal::hold_for_switch`]).
pub(crate) async fn refuse_retired<C>(
    module: &Module<C>,
    names: &[(String, String)],
) -> Result<(), Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let gate = module.journal().gate();
    for (_, session) in names {
        if let Some(state) = gate.retired(session) {
            return Err(retire_refusal(session, state));
        }
    }
    // A module without stores keeps no retire record either.
    let Some((context_db, _)) = module.store_paths() else {
        return Ok(());
    };
    let ids: Vec<String> = names.iter().map(|(_, session)| session.clone()).collect();
    let closed = tokio::task::spawn_blocking(move || -> Result<Option<String>, Refusal> {
        let conn = read_only(&context_db)?;
        for id in ids {
            if crate::retire::rows::closed_chat(&conn, &id)
                .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error.to_string(), None))?
            {
                return Ok(Some(id));
            }
        }
        Ok(None)
    })
    .await
    .map_err(stopped)??;
    match closed {
        Some(session) => Err(retired(&session)),
        None => Ok(()),
    }
}

/// The answer for chat id `session` while a retire holds it as `state`.
pub(crate) fn retire_refusal(session: &str, state: Retired) -> Refusal {
    match state {
        Retired::Deciding => Refusal::new(
            CHAT_HELD,
            "A retire of this chat's agent is deciding whether to delete it; retry shortly.",
            Some(json!({"cause": "retire_deciding"})),
        ),
        // An erase holds the chat only until its own attempt ends, so a
        // repeat helps here too, under its own cause.
        Retired::Erasing => Refusal::new(
            CHAT_HELD,
            "This chat is being erased; retry shortly.",
            Some(json!({"cause": "erasing"})),
        ),
        Retired::Deleting | Retired::Deleted => retired(session),
    }
}

fn retired(session: &str) -> Refusal {
    Refusal::new(
        SESSION_RETIRED,
        format!("Chat {session} was closed by a retire of its agent on this computer."),
        None,
    )
}

/// End every sticky hold on `names` the only way one may end: read the
/// mover's records of that move and load them into the gate the way a
/// chat's Setup does (`Module::learn_local_moves`), so
/// the gate holds what they say (moving, moved, or free). If a read fails
/// again, the hold stays sticky and the operation is refused as held, to
/// be repeated.
async fn settle_sticky<C>(module: &Module<C>, names: &[(String, String)]) -> Result<(), Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let gate = module.journal().gate();
    for (token, to) in gate.sticky_moves(names) {
        // A record a refused move could not take back is taken back first:
        // with no mover record it is a stale claim and is removed.
        let cleanup = module
            .harness_switch()
            .cleanups
            .lock()
            .expect("harness switch cleanups")
            .get(&token)
            .cloned();
        if let Some(cleanup) = cleanup {
            let removed = tokio::task::spawn_blocking(move || cleanup.take_back(None))
                .await
                .unwrap_or_else(|_| Err("the write stopped".into()));
            if let Err(error) = removed {
                tracing::warn!(
                    %error,
                    "ck-mc: harness switch: could not take back its record again"
                );
                return Err(cleanup_failed());
            }
            module
                .harness_switch()
                .cleanups
                .lock()
                .expect("harness switch cleanups")
                .remove(&token);
        }
        let (context_db, _) = module.store_paths().ok_or_else(store_unavailable)?;
        let moves = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if FAIL_RECORD_READ.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("the test failed the read".to_owned());
            }
            let mut conn = rusqlite::Connection::open_with_flags(
                &context_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| error.to_string())?;
            crate::agent_data::gate::SetupMoves::read(&mut conn, &to)
        })
        .await
        .unwrap_or_else(|_| Err("the read of the move records stopped".into()));
        match moves {
            Ok(moves) => {
                module.learn_local_moves(moves);
                gate.unstick(token);
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "ck-mc: harness switch: could not read the move records of a chat it holds closed"
                );
                return Err(Refusal::new(
                    CHAT_HELD,
                    "A move of one of these chats may have started and its records could not be read; send the same request again.",
                    Some(json!({"cause": "move_records_unread", "rerun": true})),
                ));
            }
        }
    }
    Ok(())
}

/// The service's record that could not be taken back, kept with the sticky
/// hold it left: the next operation on those names takes it back first.
#[derive(Clone)]
struct Cleanup {
    context_db: std::path::PathBuf,
    key: String,
    source: Chat,
    destination: Chat,
}

impl Cleanup {
    /// Put `prior` back as the record's value (`None`: remove the record),
    /// unless the mover's record shows the move started: a service record
    /// means something only together with a mover record.
    fn take_back(&self, prior: Option<&str>) -> Result<(), String> {
        #[cfg(test)]
        {
            let left = FAIL_TAKE_BACK.load(std::sync::atomic::Ordering::SeqCst);
            if left > 0 {
                FAIL_TAKE_BACK.store(left - 1, std::sync::atomic::Ordering::SeqCst);
                return Err("the test failed the write".into());
            }
        }
        crate::context_db::ContextDb::open_for_move(&self.context_db).and_then(|db| {
            db.with_connection(|conn| {
                if move_record(conn, &self.source, &self.destination)
                    .map_err(|refusal| refusal.message)?
                    .is_some()
                {
                    return Ok(());
                }
                match prior {
                    Some(value) => conn.execute(
                        "INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
                        rusqlite::params![self.key, value],
                    ),
                    None => conn.execute(
                        "DELETE FROM schema_migrations_meta WHERE key = ?1",
                        [&self.key],
                    ),
                }
                .map(|_| ())
                .map_err(|error| error.to_string())
            })
        })
    }
}

/// Puts the service's record back as it was when dropped, unless the
/// mover's record shows the move started. Dropped on every end of the store
/// task that is not a finished move, an unwinding panic included. When the
/// write fails, `failed` gets the record, and the operation keeps both names
/// held.
struct RecordPutBack {
    cleanup: Cleanup,
    /// The value before this run wrote its own, if any.
    prior: Option<String>,
    failed: std::sync::Arc<Mutex<Option<Cleanup>>>,
    /// The mover answered that the move is done: the record stays.
    finished: bool,
}

impl Drop for RecordPutBack {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Err(error) = self.cleanup.take_back(self.prior.as_deref()) {
            tracing::warn!(
                %error,
                "ck-mc: harness switch: could not take back its record after the mover refused"
            );
            *self
                .failed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(self.cleanup.clone());
        }
    }
}

/// The refusal while a record the service could not take back keeps the
/// names held.
fn cleanup_failed() -> Refusal {
    Refusal::new(
        CHAT_HELD,
        "The move did not start, but its record could not be taken back; send the same request again.",
        Some(json!({"cause": "cleanup_failed", "rerun": true})),
    )
}

/// A mover's `session_already_moved` names the chat the old chat moved to
/// (`moved_to`), read from the old chat's move record, so a caller can tell
/// a move to its own destination (complete) from a move elsewhere.
fn with_moved_to(context_db: &std::path::Path, source: &Chat, mut refusal: Refusal) -> Refusal {
    if refusal.code != "session_already_moved" || refusal.detail.is_some() {
        return refusal;
    }
    let record = read_only(context_db).ok().and_then(|conn| {
        crate::move_batches::record(
            &conn,
            &crate::move_in::fence_key(&source.harness, &source.session),
        )
        .ok()
        .flatten()
    });
    if let Some(record) = record.filter(|record| {
        matches!(record["state"].as_str(), Some("moving" | "moved"))
            && record["runner"].is_string()
            && record["harness"].is_string()
            && record["session"].is_string()
    }) {
        refusal.detail = Some(json!({"moved_to": {
            "runner": record["runner"],
            "harness": record["harness"],
            "session": record["session"],
        }}));
    }
    refusal
}

/// `move.check`: hold both names against other movers, withdraw pending notes
/// from the idle source chat, then inspect the list without writing move rows.
async fn check<C>(module: &Module<C>, params: MoveParams, owner: u64) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let started = Instant::now();
    let timing = timing::Report::default();
    let switch_id = params.switch_id.clone();
    let answer = check_timed(module, params, owner, &timing).await;
    let ok = answer.as_ref().is_ok_and(|value| value["ok"] == true);
    let obstacles = answer
        .as_ref()
        .ok()
        .and_then(|value| value["obstacles"].as_array())
        .map_or(0, Vec::len);
    timing.check(&switch_id, started.elapsed(), ok, obstacles);
    answer
}

async fn check_timed<C>(
    module: &Module<C>,
    params: MoveParams,
    owner: u64,
    timing: &timing::Report,
) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let _hold = hold(module, &params, SwitchKind::Check, owner).await?;
    module
        .retract_idle_sends(&params.source.session_ref())
        .await;
    let began = Instant::now();
    let request = read_list(module, &params).await;
    timing.add(timing::Part::Plan, began.elapsed());
    let request = request?;
    let (context_db, sessions_db) = module.store_paths().ok_or_else(store_unavailable)?;
    let config = module.settings();
    let timing = timing.clone();
    tokio::task::spawn_blocking(move || {
        let _bound = timing.bind();
        let _read = timing::start(timing::Part::Plan);
        #[cfg(test)]
        before_store_work();
        // The mover's read-only twin, on connections of its own that make
        // no startup writes.
        let db = crate::context_db::ContextDb::open_for_move(&context_db)
            .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
        let store = crate::store::Store::open_for_move(&sessions_db)
            .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
        #[cfg(test)]
        rehearsal_tests::timing::attach(&db, &store);
        let summaries = {
            let conn = read_only(&context_db)?;
            let summaries: u64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM compartments WHERE session_id = ?1 AND harness = ?2",
                    rusqlite::params![params.source.session, params.source.harness],
                    |row| crate::store::read_unsigned(row, 0),
                )
                .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error.to_string(), None))?;
            // A chat is known when the module saved state for it, or when a
            // move of it to this destination is already recorded.
            let saved = store
                .has_rows(&params.source.session_ref())
                .map_err(|error| Refusal::new(STORE_UNAVAILABLE, error, None))?;
            if !saved && move_record(&conn, &params.source, &params.destination)?.is_none() {
                return Err(Refusal::new(
                    SESSION_UNKNOWN,
                    format!(
                        "This module has no saved state of chat {}/{}.",
                        params.source.harness, params.source.session
                    ),
                    None,
                ));
            }
            summaries
        };
        let report = crate::move_in::inspect_move_list(
            &db, &store, &request, &params.source.runner, &config,
        )
        .map_err(|error| Refusal::new(list::LIST_UNREADABLE, error, None))?;
        let hidden = report.hidden_unsummarized;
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
            let mut answer = json!({"state": "done", "ok": true, "messages": messages, "summaries": summaries, "hidden_unsummarized": hidden});
            if let Some(stats) = report.closed {
                answer["edits_carried"] = stats.edits_carried.into();
                answer["originals_restored"] = stats.originals_restored.into();
                answer["prompt_tokens"] = stats.prompt_tokens.into();
            }
            answer
        } else {
            for (kind, message) in report.details_with_kinds() {
                tracing::info!(switch_id = %params.switch_id, kind, detail = message,
                    "ck-mc: harness switch: move.check obstacle");
            }
            json!({"state": "done", "ok": false, "obstacles": obstacles, "hidden_unsummarized": hidden})
        })
    })
    .await
    .map_err(stopped)?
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
    run_hook(&BEFORE_STORE_WORK);
}

/// A test's hook, run once by a move operation's next call right after its
/// first question (is either chat retired) has passed, while the call's
/// store reads are still ahead: a retire set here lands after that look.
#[cfg(test)]
pub(crate) static AFTER_RETIRE_LOOK: Mutex<Option<BeforeStoreWork>> = Mutex::new(None);

/// A test's hook, run once on a finished work's own task right after it
/// handed its outcome to its callers: holding it there stands for that
/// thread being descheduled at that instant.
#[cfg(test)]
pub(crate) static AFTER_ANSWER: Mutex<Option<BeforeStoreWork>> = Mutex::new(None);

/// A test's hook, run once on the blocking thread of a `move.run` call's
/// read of a finished move's saved reply, before it reads: a retire, or an
/// identical call, can land there while the call awaits.
#[cfg(test)]
pub(crate) static DURING_STORED_READ: Mutex<Option<BeforeStoreWork>> = Mutex::new(None);

#[cfg(test)]
fn run_hook(slot: &Mutex<Option<BeforeStoreWork>>) {
    let hook = slot.lock().unwrap().take();
    if let Some(hook) = hook {
        hook();
    }
}

/// A test's signal, sent when a move starts waiting for the chats'
/// workers.
#[cfg(test)]
pub(crate) static QUIESCING: Mutex<Option<tokio::sync::oneshot::Sender<()>>> = Mutex::new(None);

/// A test's switch: the read of the mover's records after it stopped fails.
#[cfg(test)]
pub(crate) static FAIL_RECORD_READ: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A test's switch: this many of the next writes that take the service's
/// record back fail.
#[cfg(test)]
pub(crate) static FAIL_TAKE_BACK: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// How long a move waits for the chats' workers to finish their jobs.
pub const QUIESCE_BUDGET: Duration = Duration::from_secs(30);

/// What the store says once the mover's task ended, however it ended.
struct Records {
    /// The destination's move records, to learn as a Setup learns them.
    moves: crate::agent_data::gate::SetupMoves,
    /// A move of these chats is recorded as started or finished.
    started: bool,
}

fn read_records(context_db: &std::path::Path, params: &MoveParams) -> Result<Records, String> {
    #[cfg(test)]
    if FAIL_RECORD_READ.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("the test failed the read".into());
    }
    let mut conn = rusqlite::Connection::open_with_flags(
        context_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let started = move_record(&conn, &params.source, &params.destination)
        .map_err(|refusal| refusal.message)?
        .is_some();
    let moves =
        crate::agent_data::gate::SetupMoves::read(&mut conn, &params.destination.session_ref())?;
    Ok(Records { moves, started })
}

/// `move.run`'s step before the mover may start, on the hold it took: wait
/// for the chats' workers under the hold that still lets them serve, so a
/// job in flight finishes and saves; then, at an instant when every worker
/// is parked, turn the hold into the run hold that stops all serving and
/// discard the workers. `chat_held` (`session_busy`) when that did not
/// happen within [`QUIESCE_BUDGET`]; nothing was written then.
pub(crate) async fn quiesce_for_move<C>(
    module: &Module<C>,
    params: &MoveParams,
    hold: &crate::agent_data::gate::SwitchHoldGuard,
) -> Result<(), Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let parked = module
        .quiesce_chats(&params.names(), QUIESCE_BUDGET, || {
            module.journal().upgrade_switch(hold)
        })
        .await;
    if parked {
        return Ok(());
    }
    Err(Refusal::new(
        CHAT_HELD,
        format!(
            "A job of one of these chats did not finish within {} seconds; nothing was moved.",
            QUIESCE_BUDGET.as_secs()
        ),
        Some(json!({"cause": "session_busy"})),
    ))
}

/// `move.run`'s step once the mover's task ended, however it ended: read
/// the mover's records and learn them as a Setup learns them, then let the
/// hold go. If the records can't be read, whether the move started is
/// unknown: the hold stays, sticky, so nothing serves these chats beside it
/// until a later read succeeds or the module restarts, and the caller is
/// told to repeat.
pub(crate) async fn after_mover<C>(
    module: &Module<C>,
    params: &MoveParams,
    hold: crate::agent_data::gate::SwitchHoldGuard,
) -> Result<bool, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let (context_db, _) = module.store_paths().ok_or_else(store_unavailable)?;
    let read = params.clone();
    let records = tokio::task::spawn_blocking(move || read_records(&context_db, &read))
        .await
        .unwrap_or_else(|_| Err("the read of the move records stopped".into()));
    match records {
        Ok(Records { moves, started }) => {
            module.learn_local_moves(moves);
            drop(hold);
            Ok(started)
        }
        Err(error) => {
            tracing::warn!(
                switch_id = %params.switch_id,
                %error,
                "ck-mc: harness switch: could not read the move records after the mover returned"
            );
            hold.stick();
            Err(incomplete())
        }
    }
}

/// `move.run`: hold both names, read the list again, turn the hold into a
/// run hold, wait for and discard both chats' workers, tie the move to its
/// list in the store, and run the mover on exactly those bytes. However the
/// mover's task ends, its records are read and learned as a Setup learns
/// them before the hold ends; if they can't be read, the names stay closed.
async fn run<C>(module: &Module<C>, params: MoveParams, owner: u64) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let started = Instant::now();
    let timing = timing::Report::default();
    let switch_id = params.switch_id.clone();
    let answer = run_timed(module, params, owner, &timing).await;
    let advanced = answer
        .as_ref()
        .is_ok_and(|value| value["source_advanced"] == true);
    timing.run(&switch_id, started.elapsed(), answer.is_ok(), advanced);
    answer
}

async fn run_timed<C>(
    module: &Module<C>,
    params: MoveParams,
    owner: u64,
    timing: &timing::Report,
) -> Outcome
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let hold = hold(module, &params, SwitchKind::Check, owner).await?;
    let began = Instant::now();
    let request = read_list(module, &params).await;
    timing.add(timing::Part::Plan, began.elapsed());
    let request = request?;
    #[cfg(test)]
    if let Some(quiescing) = QUIESCING.lock().unwrap().take() {
        let _ = quiescing.send(());
    }
    quiesce_for_move(module, &params, &hold).await?;
    let (context_db, sessions_db) = module.store_paths().ok_or_else(store_unavailable)?;
    let config = module.settings();
    let work = params.clone();
    let gate = std::sync::Arc::clone(module.journal().gate());
    let names = params.names();
    let failed = std::sync::Arc::new(Mutex::new(None));
    let put_back_failed = std::sync::Arc::clone(&failed);
    let timing = timing.clone();
    let joined = tokio::task::spawn_blocking(move || -> Result<crate::move_in::Moved, Refusal> {
        let _bound = timing.bind();
        let failed = put_back_failed;
        // As `ck-mc move-in` does: an agent-data move that holds either name
        // refuses before any write.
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
        )
        .map_err(mover_refusal)?;
        // Every list this service takes changes the chat's name, so the
        // stores open without any startup write.
        let db = crate::context_db::ContextDb::open_for_move(&context_db).map_err(mover_refusal)?;
        let store = crate::store::Store::open_for_move(&sessions_db).map_err(mover_refusal)?;
        #[cfg(test)]
        rehearsal_tests::timing::attach(&db, &store);
        let record_key = record_key(&work.source.harness, &work.source.session);
        let prior = db.with_connection(|conn| {
            let standing = Standing::read(conn, &work)?;
            if let Some(refusal) = standing.refusal(&work) {
                return Err(refusal);
            }
            if standing != Standing::Unstarted {
                return Ok(None);
            }
            {
                let _read = timing::start(timing::Part::Plan);
                crate::move_in::validate_closed_start(conn, &store, &request, &work.source.runner)
                    .map_err(mover_refusal)?;
            }
            let prior: Option<String> = conn
                .query_row(
                    "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                    [&record_key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| Refusal::new(MOVE_FAILED, error.to_string(), None))?;
            // With no mover record a record of another version is a stale
            // claim like any other; replacing it is said once.
            if let Some(version) = prior
                .as_deref()
                .and_then(|value| serde_json::from_str::<Value>(value).ok())
                .and_then(|value| value["version"].as_u64())
                .filter(|version| *version != u64::from(RECORD_VERSION))
            {
                tracing::info!(
                    switch_id = %work.switch_id,
                    version,
                    "ck-mc: harness switch: replaced a record of a version this build does not know"
                );
            }
            let record = ServiceRecord {
                version: RECORD_VERSION,
                to: work.destination.clone(),
                list_sha256: work.list.sha256.clone(),
                messages_checksum: request.messages_checksum(),
                list_tag_floor: Some(request.list_tag_floor()),
            };
            let _save = timing::start(timing::Part::Save);
            conn.execute(
                "INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
                rusqlite::params![
                    record_key,
                    serde_json::to_string(&record).expect("the record serializes"),
                ],
            )
            .map_err(|error| Refusal::new(MOVE_FAILED, error.to_string(), None))?;
            Ok(Some(prior))
        })?;
        // Until the mover's answer says the move is done, the record is put
        // back on every end of this task that leaves no started move, a
        // refusal or an unwinding panic alike.
        let mut put_back = prior.map(|prior| RecordPutBack {
            cleanup: Cleanup {
                context_db: context_db.clone(),
                key: record_key.clone(),
                source: work.source.clone(),
                destination: work.destination.clone(),
            },
            prior,
            failed: std::sync::Arc::clone(&failed),
            finished: false,
        });
        #[cfg(test)]
        before_store_work();
        // The mover's own records change what the gate will answer for both
        // names once learned; its start and end wake whoever follows them.
        gate.wake(&names);
        let moved = crate::move_in::move_list_from_runner(
            db,
            &store,
            &config,
            &request,
            &work.source.runner,
        )
        .map_err(mover_refusal);
        gate.wake(&names);
        if moved.is_ok() {
            if let Some(put_back) = &mut put_back {
                put_back.finished = true;
            }
        }
        moved.map_err(|refusal| with_moved_to(&context_db, &work.source, refusal))
    })
    .await;
    // The record could not be taken back: both names stay held, as after a
    // failed read of the records, until the next operation takes it back.
    let failed = failed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(cleanup) = failed {
        module
            .harness_switch()
            .cleanups
            .lock()
            .expect("harness switch cleanups")
            .insert(hold.token(), cleanup);
        hold.stick();
        return Err(cleanup_failed());
    }
    let move_started = after_mover(module, &params, hold).await?;
    let moved = match joined {
        Ok(moved) => moved?,
        // The task stopped (it panicked) after the move started.
        Err(_) if move_started => return Err(incomplete()),
        Err(error) => return Err(stopped(error)),
    };
    // The new chat's rows are in place: the app reads know it before its
    // first Setup.
    module.app_installed(&params.destination.session_ref());
    let late_rows: u64 = moved.late_source_rows.values().sum();
    if late_rows > 0 {
        tracing::info!(
            switch_id = %params.switch_id,
            late_rows,
            "ck-mc: harness switch: rows written to the old chat while it moved stay under its old name"
        );
    }
    Ok(run_answer(&moved))
}

/// The codes the mover, its store openings and its offline gate check put
/// at the start of an error line. Only these become refusal codes; any other
/// line is `move_failed` with its text.
const MOVER_CODES: &[&str] = &[
    "added_row_first",
    "border_mismatch",
    "border_past_cut",
    CHAT_HELD,
    "context_wal_required",
    "fact_link_crosses_publications",
    "first_request_too_large",
    "first_view_invalid",
    "harness_conflict",
    "history_head_unavailable",
    "incoming_move_unfinished",
    "invalid_messages",
    "invalid_request",
    "invalid_search_skip",
    list::LIST_UNREADABLE,
    "message_id_repeated",
    "move_checkpoint_failed",
    "move_in_progress",
    "move_plan_changed",
    "move_progress_invalid",
    "move_reply_unavailable",
    "move_source_changed",
    "move_store_version_mismatch",
    "order_differs",
    "ordinal_mismatch",
    "ordinal_unanchored",
    "ordinal_unmapped",
    "pi_alignment_fallback",
    "primer_candidate_collision",
    "primer_message_unmapped",
    "renumber_conflict",
    "renumber_plan_has_left_out_endpoint",
    "renumbering_unsupported",
    crate::agent_data::snapshot::SEALED_HISTORY,
    "session_already_moved",
    "session_id_kept",
    "session_moved",
    "session_moving",
    "session_not_summarized",
    "source_incomplete",
    "state_read_failed",
    "state_save_failed",
    "store_in_use",
    "store_lock",
    "store_too_new",
    "summaries_do_not_reach_newest",
    "summary_covers_no_runner_entry",
    "target_exists",
    "translated_move_requires_new_session",
    "view_mismatch",
];

/// The mover's error line as a refusal: its own code when it is one of
/// [`MOVER_CODES`], and `move_incomplete` with `rerun: true` for a move that
/// started and did not finish, as `ck-mc move-in` answers it.
fn mover_refusal(error: String) -> Refusal {
    if let Some(rest) = error.strip_prefix(crate::move_in::MOVE_INCOMPLETE) {
        return Refusal::new(
            MOVE_INCOMPLETE,
            rest.trim_start(),
            Some(json!({"rerun": true})),
        );
    }
    match error.split_once(':') {
        Some((code, rest)) if MOVER_CODES.contains(&code) => {
            Refusal::new(code, rest.trim_start(), None)
        }
        _ => Refusal::new(MOVE_FAILED, error, None),
    }
}

#[cfg(test)]
pub(crate) mod rehearsal_tests;
#[cfg(test)]
mod tests;
