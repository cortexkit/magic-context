//! The in-memory gate: which sessions a move holds, from the agent-data
//! journal and the same-computer move fences.
//!
//! Every surface that serves a session asks [`Gate::check`] first: Setup,
//! notices, rides, tool calls, `pre_user`, app reads and context reads, and
//! the session's worker again when it takes a job off its queue. A session
//! no move names costs one atomic load, so sessions that are not moving pay
//! nothing measurable per step.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;

use cortexkit_role_agent_data::release::ArchiveId;
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::wire::Refusal;
use serde_json::{json, Value};

use super::journal::{self, Contents, MovingState};
use crate::move_in::{fence_key, FENCE_PREFIX};

#[path = "import_holds.rs"]
pub(crate) mod import_holds;
use import_holds::{ChatName, ImportHold};

// The shared schema's primary key already supplies this index. Do not let
// SQLite choose to scan unrelated metadata instead of seeking the range.
const LOCAL_FENCE_RANGE: &str = "SELECT key, value FROM schema_migrations_meta
    INDEXED BY sqlite_autoindex_schema_migrations_meta_1 WHERE key>=?1 AND key<?2";

fn end_of_fence_range() -> String {
    // ';' immediately follows ':' under SQLite's binary collation. The
    // explicit bounds let SQLite seek the index even with bound parameters.
    format!("{};", FENCE_PREFIX.trim_end_matches(':'))
}

/// The refusal for a session a move holds on this machine: frozen at the
/// source, staged or being installed at the receiver. Every session also
/// gets it while the journal cannot be read.
pub const SESSION_MOVING: &str = "session_moving";
/// The refusal for a session moved away or archived.
pub const SESSION_MOVED: &str = "session_moved";

/// Why a session is not served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gated {
    /// [`SESSION_MOVING`] or [`SESSION_MOVED`].
    pub code: &'static str,
    /// The journal's identifier for an agent-data move, if known. Local
    /// moves are not recorded in that journal.
    pub cut: Option<String>,
    pub message: String,
    /// The chat id is held by a retire of its agent, not by a move.
    pub retired: bool,
    /// `{"cut": ...}` for a moving session. For a moved one, `{"holder":
    /// ...}` naming the receiving computer's box id when the release named
    /// one, and `{}` when it named none. `{"archive": ...}` for an archived
    /// session. `{"moved_to": ...}` for a local move with a known destination.
    /// Nothing for an unreadable journal.
    pub detail: Option<Value>,
}

impl Gated {
    /// The refusal every wire surface sends for it.
    pub fn refusal(&self) -> Refusal {
        Refusal::new(self.code, self.message.clone(), self.detail.clone())
    }

    /// One line for the offline tools: the code first, then the cut, so a
    /// script can read both.
    pub fn line(&self) -> String {
        match &self.cut {
            Some(cut) => format!("{}: cut {cut}: {}", self.code, self.message),
            None => format!("{}: {}", self.code, self.message),
        }
    }
}

/// One session a journal entry holds.
#[derive(Clone, Debug)]
struct Hold {
    runner: String,
    harness: String,
    cut: String,
    kind: Kind,
}

#[derive(Clone, Debug)]
enum Kind {
    Moving(MovingState),
    /// The receiving computer's box id, when the release named one.
    Moved {
        holder_box: Option<String>,
    },
    Archived(ArchiveId),
}

/// An outgoing fence is a hold for all runners. An incoming fence ends a
/// chain and does not hold the destination, even if it changed runners.
#[derive(Debug)]
enum LocalMove {
    Moving { to: SessionRef },
    Away { next: String, warned: AtomicBool },
    In(SessionRef),
}

fn chat_name(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix(FENCE_PREFIX)?.split_once(':')
}

/// A chat's key in the gate's map of harness-switch holds.
fn switch_key(harness: &str, session: &str) -> (String, String) {
    (harness.to_owned(), session.to_owned())
}

fn destination(record: &Value) -> Option<SessionRef> {
    if !matches!(record["state"].as_str(), Some("moving" | "moved")) {
        return None;
    }
    Some(SessionRef::new(
        record["runner"].as_str()?,
        record["harness"].as_str()?,
        record["session"].as_str()?,
    ))
}

pub(crate) struct SetupMoves(Vec<(SessionRef, Value)>);

/// Why the search indexer writes nothing for a chat: a same-computer move
/// holds its name while it runs or has moved the chat to another name, or a
/// retire is deleting the chat. The indexer also writes nothing for a
/// retired chat whose delete has ended or was parked (no longer retried)
/// while the retire's store fence, the triggers that drop new rows for the
/// chat, still stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalMoveHold {
    Moving,
    Away,
    Retired,
}

impl LocalMoveHold {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Moving => SESSION_MOVING,
            Self::Away => SESSION_MOVED,
            Self::Retired => "session_retired",
        }
    }
}

impl SetupMoves {
    /// An ordinary or incoming Setup reads exactly one key. An outgoing
    /// Setup follows the chain in the same SQLite snapshot, so a second
    /// move cannot land halfway through the lookup.
    pub(crate) fn read(conn: &mut rusqlite::Connection, at: &SessionRef) -> Result<Self, String> {
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        Self::read_in(&tx, at)
    }

    pub(crate) fn read_in(conn: &rusqlite::Connection, at: &SessionRef) -> Result<Self, String> {
        Self::lookup(at, |key| crate::move_batches::record(conn, key))
    }

    /// The local fence owns a harness/session pair, not a runner. A finished
    /// incoming record lets the destination index under its own name.
    pub(crate) fn local_hold(&self) -> Option<LocalMoveHold> {
        let (at, record) = self.0.first()?;
        let to = destination(record)?;
        if record["state"] == "moving" {
            Some(LocalMoveHold::Moving)
        } else if at.harness != to.harness || at.session != to.session {
            Some(LocalMoveHold::Away)
        } else {
            None
        }
    }

    fn lookup(
        at: &SessionRef,
        mut read: impl FnMut(&str) -> Result<Option<Value>, String>,
    ) -> Result<Self, String> {
        let mut records = Vec::new();
        let mut at = at.clone();
        for _ in 0..=16 {
            let record = match read(&fence_key(&at.harness, &at.session)) {
                Ok(Some(record)) => record,
                Ok(None) => break,
                Err(error) if records.is_empty() => return Err(error),
                // A failed later read must not undo the outgoing hold we
                // already found. Its chain is broken at the unreadable row.
                Err(_) => break,
            };
            let next = destination(&record)
                .filter(|_| record["state"] == "moved")
                .filter(|to| at.harness != to.harness || at.session != to.session);
            records.push((at, record));
            let Some(next) = next else { break };
            at = next;
        }
        Ok(Self(records))
    }
}

/// What a harness switch (the `mc-harness-switch/v1` service) is doing
/// with a chat it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitchKind {
    /// `move.check`: it reads the chat and writes nothing, so the chat is
    /// still served; only another mover is kept out.
    Check,
    /// `move.run`: the mover rewrites the chat's rows, so nothing serves
    /// either name until the mover's own records take over.
    Run,
}

/// One chat name a harness switch holds in memory.
#[derive(Clone, Debug)]
struct SwitchHold {
    /// Tells the holds of one switch operation from another's.
    token: u64,
    /// The harness switch's piece of work that took it, if one did: a
    /// later call under that work's key must not count the work's own hold
    /// as another operation's.
    owner: Option<u64>,
    kind: SwitchKind,
    /// Where the chat is moving to, named in the refusal.
    to: SessionRef,
    /// Kept after its operation ended, because the mover's records could
    /// not be read: the chat stays closed until a later switch operation on
    /// it reads them successfully, or the module restarts.
    sticky: bool,
}

#[derive(Debug, Default)]
struct Index {
    /// Set when the journal could not be read: every session is refused,
    /// because an unread journal may name any of them.
    unreadable: Option<String>,
    /// By session id; a session id is shared by few (runner, harness) pairs.
    holds: HashMap<String, Vec<Hold>>,
    /// Keyed exactly as in mc.db. Only outgoing records count as holds.
    local: HashMap<String, LocalMove>,
    /// Chats a harness switch in this process holds while it checks or
    /// moves them, by harness and session id (the rows a move rewrites
    /// belong to every runner of that name). Keyed by the two names, never
    /// by a joined key that would have to be split again: a harness id may
    /// contain `:`, the separator that joins the prefix, harness and session
    /// in the mover's record key ([`fence_key`]). They live in memory
    /// only: after a restart the mover's own records are what holds.
    switch: HashMap<(String, String), SwitchHold>,
    imports: HashMap<ChatName, ImportHold>,
}

impl Index {
    /// Whether anything makes [`Gate::check`] look past its fast path.
    fn any(&self) -> bool {
        self.unreadable.is_some()
            || !self.holds.is_empty()
            || !self.switch.is_empty()
            || !self.imports.is_empty()
            || self
                .local
                .values()
                .any(|entry| matches!(entry, LocalMove::Away { .. } | LocalMove::Moving { .. }))
    }
}

impl Index {
    /// An outgoing record is final: move-in will not reuse either old name.
    /// Keep a learned outgoing record if an overlapping Setup saw an older
    /// incoming one. Return true only when this name first becomes held.
    fn learn(&mut self, key: String, to: SessionRef) -> bool {
        if matches!(self.local.get(&key), Some(LocalMove::Away { .. })) {
            return false;
        }
        let next = fence_key(&to.harness, &to.session);
        let away = key != next;
        self.local.insert(
            key,
            if away {
                LocalMove::Away {
                    next,
                    warned: AtomicBool::new(false),
                }
            } else {
                LocalMove::In(to)
            },
        );
        away
    }

    fn learn_moving(&mut self, key: String, to: SessionRef) -> bool {
        if matches!(
            self.local.get(&key),
            Some(LocalMove::Away { .. } | LocalMove::Moving { .. })
        ) {
            return false;
        }
        self.local.insert(key, LocalMove::Moving { to });
        true
    }

    fn local_refusal(
        &self,
        harness: &str,
        session: &str,
        was_deleted: impl Fn(&str) -> bool,
    ) -> Result<(), Gated> {
        let key = fence_key(harness, session);
        let moving = |to: &SessionRef| {
            Gated {
            code: SESSION_MOVING,
            cut: None,
            retired: false,
            message: format!("Chat {harness}/{session} is moving to {}/{} on this computer; retry after the move finishes.", to.harness, to.session),
            detail: Some(json!({"moving_to": to})),
        }
        };
        let (next, warned) = match self.local.get(&key) {
            Some(LocalMove::Away { next, warned }) => (next, warned),
            Some(LocalMove::Moving { to }) => return Err(moving(to)),
            _ => return Ok(()),
        };
        let mut next = next;
        let mut destination_deleted = false;
        for _ in 0..16 {
            match self.local.get(next) {
                Some(LocalMove::In(to)) => {
                    return Err(Gated {
                        code: SESSION_MOVED,
                        cut: None,
                        retired: false,
                        message: format!(
                            "Chat {harness}/{session} moved to {}/{} on this computer.",
                            to.harness, to.session
                        ),
                        detail: Some(json!({"moved_to": to})),
                    });
                }
                Some(LocalMove::Away { next: later, .. }) => next = later,
                Some(LocalMove::Moving { to }) => return Err(moving(to)),
                None => {
                    destination_deleted = chat_name(next).is_some_and(|(_, id)| was_deleted(id));
                    break;
                }
            }
        }
        if !warned.swap(true, Ordering::Relaxed) {
            if destination_deleted {
                tracing::info!(%harness, %session, "ck-mc: session: the chat this name moved to has been deleted");
            } else {
                tracing::warn!(
                    %harness,
                    %session,
                    "ck-mc: session: local move chain is broken or exceeds 16 hops; its destination is unknown"
                );
            }
        }
        Err(Gated {
            code: SESSION_MOVED,
            cut: None,
            retired: false,
            message: format!("Chat {harness}/{session} moved away on this computer."),
            detail: Some(json!({})),
        })
    }
}

/// How a retire of its agent holds a chat id, under every runner and
/// harness ([`crate::retire`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retired {
    /// The retire is deciding whether the chat is all the retired agent's;
    /// it may still be left stored and served again.
    Deciding,
    /// The standalone chat is held until its erase attempt finishes.
    Erasing,
    /// Its rows are being deleted.
    Deleting,
    /// Its rows are gone: the chat id is closed on this computer for ever.
    Deleted,
}

impl Retired {
    fn name(self) -> &'static str {
        match self {
            Retired::Deciding => "deciding",
            Retired::Erasing => "erasing",
            Retired::Deleting => "deleting",
            Retired::Deleted => "deleted",
        }
    }
}

/// What one change of the gate concerns: chat names (harness and session
/// id, any runner), a chat id under every harness (a retire), or every
/// chat (the journal could not be read, or was read again after that).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GateChange {
    Names(Vec<(String, String)>),
    ChatId(String),
    All,
}

impl GateChange {
    /// Whether this change may have changed what the gate answers for the
    /// chat with this harness and session id.
    pub(crate) fn concerns(&self, harness: &str, session: &str) -> bool {
        match self {
            Self::Names(names) => names
                .iter()
                .any(|(h, s)| (h.is_empty() || h == harness) && s == session),
            Self::ChatId(id) => id == session,
            // No live follower receives `All` today: it is sent when the
            // journal turns out unreadable while it loads, before anything
            // follows the gate, and by a rebuild after that, which a running
            // module never makes ([`Gate::rebuild`]). Reading the journal
            // again while serving would make it reachable; every follower
            // must then read its chat again.
            Self::All => true,
        }
    }
}

/// The channel [`Gate`] tells its changes on. A follower that falls more
/// than its capacity behind is told it lagged and treats that as a change
/// of every chat.
#[derive(Debug)]
struct Changes(tokio::sync::broadcast::Sender<GateChange>);

impl Default for Changes {
    fn default() -> Self {
        Self(tokio::sync::broadcast::channel(64).0)
    }
}

/// A gate change that is already visible in the gate's state and not yet
/// told to its followers. A transition made under the journal's lock
/// returns one, and the journal tells it ([`Gate::tell`]) after dropping
/// that lock. Empty while nobody follows the gate.
#[must_use = "a pending gate change must be told once the caller's locks are released"]
#[derive(Debug)]
pub(crate) struct PendingChange(Option<GateChange>);

/// A test's hook, run each time the gate tells a change, to observe what
/// is still locked at that moment.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct OnTell(std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>);

#[cfg(test)]
impl OnTell {
    pub(crate) fn set(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.0.lock().unwrap() = Some(std::sync::Arc::new(hook));
    }

    fn run(&self) {
        let hook = self.0.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
impl std::fmt::Debug for OnTell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnTell")
    }
}

#[derive(Debug, Default)]
pub struct Gate {
    /// Tells whoever follows a chat (a harness switch's
    /// `summarizer.watch`) that what the gate answers for it may have
    /// changed. Sent after each transition, never on a check.
    changes: Changes,
    #[cfg(test)]
    pub(crate) on_tell: OnTell,
    /// False while the journal is readable and neither it nor local moves
    /// hold a session, so a check is this one load and nothing else.
    any: AtomicBool,
    index: RwLock<Index>,
    /// False while a retire holds no chat id.
    any_retired: AtomicBool,
    /// Chat ids a retire holds. Kept apart from the journal's holds, which
    /// [`Self::rebuild`] replaces.
    retired: RwLock<HashMap<String, Retired>>,
    /// Chat ids a move's prepare is working on before its freeze makes the
    /// journal hold them. Taken and checked under `retired`'s write lock, so
    /// a retire and a move never both start on one chat id.
    move_claims: std::sync::Mutex<HashMap<String, usize>>,
}

impl Gate {
    /// Whether the session with this runner, harness and session id is
    /// served. Runner surfaces (Setup, notices, rides, tool calls, hooks)
    /// name the full key.
    pub fn check(&self, key: &SessionRef) -> Result<(), Gated> {
        self.check_with(&key.harness, &key.session, Some(&key.runner), true)
    }

    /// Setup checks the journal before discovering local moves. A known
    /// local hold must not prevent Setup from catching a newer move in its
    /// chain; the full gate is checked after the keyed read.
    pub(crate) fn check_journal(&self, key: &SessionRef) -> Result<(), Gated> {
        self.check_with(&key.harness, &key.session, Some(&key.runner), false)
    }

    /// The same, for a read that names no runner or reads rows every runner
    /// shares: `mc.db` keys a session's rows by harness and session id
    /// alone, so any entry with that harness and session id refuses it.
    pub fn check_any_runner(&self, harness: &str, session: &str) -> Result<(), Gated> {
        self.check_with(harness, session, None, true)
    }

    /// What the agent-data journal alone answers for this harness and
    /// session id under any runner: a move between computers holding it,
    /// released to another computer, archived, or a journal that can't be
    /// read. A retire's hold, local moves and harness-switch holds are left
    /// out: the harness switch asks those in its own words.
    pub(crate) fn check_journal_any_runner(
        &self,
        harness: &str,
        session: &str,
    ) -> Result<(), Gated> {
        self.check_moves(harness, session, None, false)
    }

    /// The harness and session id of every session a move holds, for a
    /// read that lists sessions, or rows of many sessions, instead of
    /// naming one: it leaves out each session [`Self::check_any_runner`]
    /// refuses. `None` while the journal can't be read, which holds every
    /// session.
    pub fn held_sessions(&self) -> Option<Vec<(String, String)>> {
        let mut held = Vec::new();
        if self.any_retired.load(Ordering::Acquire) {
            // A retire holds the chat id under every harness: an empty
            // harness stands for any.
            let retired = self.retired.read().expect("agent-data gate");
            held.extend(
                retired
                    .keys()
                    .map(|session| (String::new(), session.clone())),
            );
        }
        if !self.any.load(Ordering::Acquire) {
            return Some(held);
        }
        let index = self.index.read().expect("agent-data gate");
        if index.unreadable.is_some() {
            return None;
        }
        held.extend(
            index
                .holds
                .iter()
                .flat_map(|(session, holds)| {
                    holds
                        .iter()
                        .map(move |hold| (hold.harness.clone(), session.clone()))
                })
                .chain(index.local.iter().filter_map(|(key, entry)| match entry {
                    LocalMove::Away { .. } | LocalMove::Moving { .. } => {
                        chat_name(key).map(|(harness, session)| (harness.into(), session.into()))
                    }
                    LocalMove::In(_) => None,
                }))
                .chain(
                    index
                        .switch
                        .iter()
                        .filter(|(_, hold)| hold.kind == SwitchKind::Run)
                        .map(|(chat, _)| chat.clone()),
                )
                .chain(index.import_names()),
        );
        Some(held)
    }

    fn check_with(
        &self,
        harness: &str,
        session: &str,
        runner: Option<&str>,
        local: bool,
    ) -> Result<(), Gated> {
        self.check_retired(session)?;
        self.check_moves(harness, session, runner, local)
    }

    /// Whether an unfinished move holds chat id `session` under any runner
    /// or harness: `Err` with [`SESSION_MOVING`] when one does or the journal
    /// can't be read, with [`SESSION_MOVED`] when it was released elsewhere.
    /// Retire holds are ignored. Local moves are ordered against the retire
    /// decision in the store, not through the agent-data journal.
    pub fn check_moves_session(&self, session: &str) -> Result<(), Gated> {
        if !self.any.load(Ordering::Acquire) {
            return Ok(());
        }
        let harnesses: Vec<String> = {
            let index = self.index.read().expect("agent-data gate");
            if index.unreadable.is_none() {
                index
                    .holds
                    .get(session)
                    .map(|holds| holds.iter().map(|hold| hold.harness.clone()).collect())
                    .unwrap_or_default()
            } else {
                vec![String::new()]
            }
        };
        let mut moved = None;
        for harness in harnesses {
            match self.check_moves(&harness, session, None, false) {
                Ok(()) => {}
                Err(gated) if gated.code == SESSION_MOVED => moved = Some(gated),
                Err(gated) => return Err(gated),
            }
        }
        moved.map_or(Ok(()), Err)
    }

    /// Every chat id a retire holds, including deletes parked after repeated
    /// failures. Multi-chat reads leave them out. Empty, without a lock,
    /// while nobody is retired.
    pub fn retired_sessions(&self) -> Vec<String> {
        if !self.any_retired.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.retired
            .read()
            .expect("agent-data gate")
            .keys()
            .cloned()
            .collect()
    }

    /// Whether a retire holds chat id `session`.
    pub fn retired(&self, session: &str) -> Option<Retired> {
        if !self.any_retired.load(Ordering::Acquire) {
            return None;
        }
        self.retired
            .read()
            .expect("agent-data gate")
            .get(session)
            .copied()
    }

    fn check_retired(&self, session: &str) -> Result<(), Gated> {
        let Some(state) = self.retired(session) else {
            return Ok(());
        };
        let detail = Some(json!({"retired": state.name()}));
        Err(match state {
            // It may still be left stored: ask again later.
            Retired::Deciding => Gated {
                code: SESSION_MOVING,
                cut: None,
                message: format!(
                    "Chat {session} is held while a retire of its agent decides whether to delete it."
                ),
                retired: true,
                detail,
            },
            Retired::Erasing => Gated {
                code: SESSION_MOVING,
                cut: None,
                message: format!("Chat {session} is held for erasure."),
                retired: true,
                detail,
            },
            // From `deleting` on the chat id is closed on this computer, as
            // one moved away is.
            Retired::Deleting | Retired::Deleted => Gated {
                code: SESSION_MOVED,
                cut: None,
                message: format!(
                    "Chat {session} belonged to a retired agent and its data is {} on this computer; it is not served here again.",
                    if state == Retired::Deleting { "being deleted" } else { "deleted" }
                ),
                retired: true,
                detail,
            },
        })
    }

    /// Follow the gate's changes from now on ([`GateChange`]).
    pub(crate) fn subscribe_changes(&self) -> tokio::sync::broadcast::Receiver<GateChange> {
        self.changes.0.subscribe()
    }

    /// Tell the gate's followers about `change`, made by the caller, after
    /// its locks are released. Nothing is built while nobody follows.
    fn changed(&self, change: impl FnOnce() -> GateChange) {
        self.tell(self.pending(change));
    }

    /// `change`, made visible already, to be told once the caller's own
    /// locks are released ([`Self::tell`]). Nothing is built while nobody
    /// follows; a follower that subscribes in between reads the gate's
    /// state fresh, which already holds the change.
    fn pending(&self, change: impl FnOnce() -> GateChange) -> PendingChange {
        PendingChange((self.changes.0.receiver_count() > 0).then(change))
    }

    /// Tell the gate's followers about a change made earlier. The journal
    /// calls this after it dropped its own guard, so a follower woken by it
    /// never finds the journal still locked by the change that woke it.
    pub(crate) fn tell(&self, pending: PendingChange) {
        #[cfg(test)]
        self.on_tell.run();
        if let Some(change) = pending.0 {
            let _ = self.changes.0.send(change);
        }
    }

    /// Tell the gate's followers that what it answers for `names` may have
    /// changed outside the gate itself: a mover in this process starting or
    /// ending its writes under a switch's run hold.
    pub(crate) fn wake(&self, names: &[(String, String)]) {
        self.changed(|| GateChange::Names(names.to_vec()));
    }

    /// Hold chat id `session` for a retire, under every runner and harness.
    pub fn hold_retired(&self, session: &str, state: Retired) {
        let before = self
            .retired
            .write()
            .expect("agent-data gate")
            .insert(session.to_owned(), state);
        self.any_retired.store(true, Ordering::Release);
        if state == Retired::Deleted {
            self.release_retired_imports(session);
        }
        if before != Some(state) {
            self.changed(|| GateChange::ChatId(session.to_owned()));
        }
    }

    /// Start a retire's decision about chat id `session`: hold it
    /// ([`Retired::Deciding`]) unless a move's prepare is working on it.
    /// Returns whether it is held.
    pub fn try_hold_deciding(&self, session: &str) -> bool {
        let mut retired = self.retired.write().expect("agent-data gate");
        if retired.get(session) == Some(&Retired::Erasing)
            || self
                .move_claims
                .lock()
                .expect("agent-data gate")
                .contains_key(session)
        {
            return false;
        }
        let new = !retired.contains_key(session);
        retired
            .entry(session.to_owned())
            .or_insert(Retired::Deciding);
        self.any_retired.store(true, Ordering::Release);
        drop(retired);
        if new {
            self.changed(|| GateChange::ChatId(session.to_owned()));
        }
        true
    }

    /// Like the retire hold, cover every harness: the archive has rows keyed
    /// by bare chat id. Unlike a retire decision, two erases cannot share it.
    pub(crate) fn try_hold_erasing(&self, session: &str) -> bool {
        let mut retired = self.retired.write().expect("agent-data gate");
        if retired.contains_key(session)
            || self
                .move_claims
                .lock()
                .expect("agent-data gate")
                .contains_key(session)
        {
            return false;
        }
        retired.insert(session.to_owned(), Retired::Erasing);
        self.any_retired.store(true, Ordering::Release);
        drop(retired);
        self.changed(|| GateChange::ChatId(session.to_owned()));
        true
    }

    pub(crate) fn release_erasing(&self, session: &str) {
        self.release_temporary(session, Retired::Erasing);
    }

    /// Claim chat id `session` for a move's prepare until the returned guard
    /// is dropped (after the freeze, which makes the journal hold it). A
    /// chat id a retire holds is refused with the retire's reason.
    pub fn claim_for_move(&self, session: &str) -> Result<MoveClaim<'_>, Gated> {
        let retired = self.retired.write().expect("agent-data gate");
        if retired.contains_key(session) {
            drop(retired);
            return Err(self
                .check_retired(session)
                .expect_err("a held chat id is refused"));
        }
        *self
            .move_claims
            .lock()
            .expect("agent-data gate")
            .entry(session.to_owned())
            .or_default() += 1;
        drop(retired);
        Ok(MoveClaim {
            gate: self,
            session: session.to_owned(),
        })
    }

    /// Serve chat id `session` again: the retire left it stored. A chat
    /// being deleted or deleted is never released.
    pub fn release_retired(&self, session: &str) {
        self.release_temporary(session, Retired::Deciding);
    }

    fn release_temporary(&self, session: &str, state: Retired) {
        let mut retired = self.retired.write().expect("agent-data gate");
        let released = retired.get(session) == Some(&state);
        if released {
            retired.remove(session);
        }
        self.any_retired
            .store(!retired.is_empty(), Ordering::Release);
        drop(retired);
        if released {
            self.changed(|| GateChange::ChatId(session.to_owned()));
        }
    }

    fn check_moves(
        &self,
        harness: &str,
        session: &str,
        runner: Option<&str>,
        local: bool,
    ) -> Result<(), Gated> {
        if !self.any.load(Ordering::Acquire) {
            return Ok(());
        }
        let index = self.index.read().expect("agent-data gate");
        if let Some(reason) = &index.unreadable {
            return Err(Gated {
                code: SESSION_MOVING,
                cut: None,
                message: format!(
                    "The agent-data move journal cannot be read, so no session is served until it is repaired or restored ({reason})."
                ),
                retired: false,
                detail: None,
            });
        }
        let Some(hold) = index.holds.get(session).and_then(|holds| {
            holds.iter().find(|hold| {
                hold.harness == harness && runner.is_none_or(|runner| hold.runner == runner)
            })
        }) else {
            if !local {
                return Ok(());
            }
            if index.import_held(harness, session) {
                return Err(Gated {
                    code: SESSION_MOVING,
                    cut: None,
                    retired: false,
                    message: format!("Chat {harness}/{session} is held by a legacy import."),
                    detail: None,
                });
            }
            // A harness switch's move holds the chat the way the mover's own
            // `moving` record will once it is written: nothing serves it.
            if let Some(hold) = index
                .switch
                .get(&switch_key(harness, session))
                .filter(|hold| hold.kind == SwitchKind::Run)
            {
                return Err(Gated {
                    code: SESSION_MOVING,
                    cut: None,
                    message: format!(
                        "Chat {harness}/{session} is moving to {}/{} on this computer; retry after the move finishes.",
                        hold.to.harness, hold.to.session
                    ),
                    retired: false,
                    detail: Some(json!({"moving_to": hold.to})),
                });
            }
            return index.local_refusal(harness, session, |id| {
                self.retired(id) == Some(Retired::Deleted)
            });
        };
        Err(match &hold.kind {
            Kind::Moving(state) => Gated {
                code: SESSION_MOVING,
                cut: Some(hold.cut.clone()),
                message: format!(
                    "Session {harness}/{session} is {} by agent-data cut {}; it is served again once the move is aborted or finished.",
                    state.describe(),
                    hold.cut
                ),
                retired: false,
                detail: Some(json!({"cut": hold.cut})),
            },
            Kind::Moved { holder_box } => Gated {
                code: SESSION_MOVED,
                cut: Some(hold.cut.clone()),
                message: format!(
                    "Session {harness}/{session} was moved to {} by agent-data cut {} and is no longer served here.",
                    journal::destination(holder_box.as_deref()),
                    hold.cut
                ),
                retired: false,
                // `holder` is the llm-runner contract's name for the box id
                // of the computer that holds the session now.
                detail: Some(match holder_box {
                    Some(holder_box) => json!({"holder": holder_box}),
                    None => json!({}),
                }),
            },
            Kind::Archived(archive) => Gated {
                code: SESSION_MOVED,
                cut: Some(hold.cut.clone()),
                message: format!(
                    "Session {harness}/{session} belongs to an agent that was archived as {} by agent-data cut {} and is no longer served here.",
                    archive.as_str(),
                    hold.cut
                ),
                retired: false,
                detail: Some(json!({"archive": archive})),
            },
        })
    }

    /// Read the move-fence key range once at startup. Incoming records are
    /// needed to distinguish a chain's real destination from a missing row.
    pub(crate) fn load_local_moves(&self, conn: &rusqlite::Connection) -> rusqlite::Result<()> {
        let mut query = conn.prepare(LOCAL_FENCE_RANGE)?;
        let end = end_of_fence_range();
        let mut rows = query.query([FENCE_PREFIX, &end])?;
        let mut index = self.index.write().expect("agent-data gate");
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let Ok(text) = row.get::<_, String>(1) else {
                continue;
            };
            let record: Value = match serde_json::from_str(&text) {
                Ok(record) => record,
                Err(_) => continue,
            };
            if let Some(to) = destination(&record) {
                let learned = chat_name(&key).is_some()
                    && if record["state"] == "moving" {
                        index.learn_moving(key, to)
                    } else {
                        index.learn(key, to)
                    };
                if learned {
                    self.any.store(true, Ordering::Release);
                }
            }
        }
        Ok(())
    }

    /// Learn the record read for Setup. A runner move writes its destination
    /// under both names at once, so an incoming record can teach us its
    /// source without another database read. Return the newly held name.
    pub(crate) fn learn_setup_moves(&self, moves: SetupMoves) -> Vec<SessionRef> {
        if moves.0.is_empty() {
            return Vec::new();
        }
        let mut index = self.index.write().expect("agent-data gate");
        let mut held = Vec::new();
        for (at, record) in moves.0 {
            let Some(to) = destination(&record) else {
                continue;
            };
            let own = fence_key(&at.harness, &at.session);
            if record["state"] == "moving" {
                for name in [Some(to.clone()), source(&record, &at.runner)]
                    .into_iter()
                    .flatten()
                {
                    if index.learn_moving(fence_key(&name.harness, &name.session), to.clone()) {
                        held.push(name);
                    }
                }
                continue;
            }
            if index.learn(own, to.clone()) {
                held.push(at.clone());
            }
            // The final destination carries the whole chain. Teach skipped
            // predecessors without extra database reads or opening old workers.
            if at.harness == to.harness && at.session == to.session {
                let mut earlier = &record;
                for _ in 0..16 {
                    let Some(name) = source(earlier, &at.runner) else {
                        break;
                    };
                    if index.learn(fence_key(&name.harness, &name.session), to.clone()) {
                        held.push(name);
                    }
                    earlier = &earlier["previous_move"];
                }
            }
        }
        if !held.is_empty() {
            self.any.store(true, Ordering::Release);
        }
        drop(index);
        if !held.is_empty() {
            self.changed(|| {
                GateChange::Names(
                    held.iter()
                        .map(|name| (name.harness.clone(), name.session.clone()))
                        .collect(),
                )
            });
        }
        held
    }

    /// Rebuild from the journal's contents. Called under the journal lock,
    /// after the change it reflects is durable; the caller tells the
    /// returned change once it dropped that lock.
    pub(super) fn rebuild(&self, contents: &Contents) -> PendingChange {
        let mut holds: HashMap<String, Vec<Hold>> = HashMap::new();
        for entry in &contents.sessions {
            // A move in flight wins over an older tombstone: the session
            // is coming back here, so it is moving, not moved or archived.
            let kind = match (&entry.moving, &entry.released) {
                (Some(moving), _) => Some((moving.cut.clone(), Kind::Moving(moving.state))),
                (None, Some(released)) => Some((
                    released.cut.clone(),
                    match &released.archive {
                        Some(archive) => Kind::Archived(archive.clone()),
                        None => Kind::Moved {
                            holder_box: released.holder_box.clone(),
                        },
                    },
                )),
                (None, None) => None,
            };
            if let Some((cut, kind)) = kind {
                holds.entry(entry.session.clone()).or_default().push(Hold {
                    runner: entry.runner.clone(),
                    harness: entry.harness.clone(),
                    cut,
                    kind,
                });
            }
        }
        // Every name held before or after: a hold that stays may still
        // have changed its state.
        let names = |holds: &HashMap<String, Vec<Hold>>| -> Vec<(String, String)> {
            holds
                .iter()
                .flat_map(|(session, holds)| {
                    holds
                        .iter()
                        .map(move |hold| (hold.harness.clone(), session.clone()))
                })
                .collect()
        };
        let mut index = self.index.write().expect("agent-data gate");
        let was_unreadable = index.unreadable.take().is_some();
        let mut touched = names(&index.holds);
        touched.extend(names(&holds));
        index.holds = holds;
        self.any.store(index.any(), Ordering::Release);
        drop(index);
        // Unreachable with a live follower today: the journal is marked
        // unreadable only while it loads (before anything can follow the
        // gate), and an unreadable journal takes no change after that, so
        // no rebuild follows one in a running module. A path that reads the
        // journal again while the module serves would make it reachable;
        // the followers then must learn that every chat may have changed.
        if was_unreadable {
            self.pending(|| GateChange::All)
        } else if !touched.is_empty() {
            self.pending(|| GateChange::Names(touched))
        } else {
            PendingChange(None)
        }
    }

    /// Whether a harness switch in this process holds the chat with this
    /// harness and session id, for a check or a move. Another mover (an
    /// agent-data freeze or install) asks this under the journal lock, the
    /// same lock the switch takes its hold under, so the two never both
    /// win.
    pub(crate) fn switch_held(&self, harness: &str, session: &str) -> bool {
        if !self.any.load(Ordering::Acquire) {
            return false;
        }
        let index = self.index.read().expect("agent-data gate");
        index.import_held(harness, session)
            || index.switch.contains_key(&switch_key(harness, session))
    }

    /// Whether a harness switch hold other than one `own` took holds the
    /// chat with this harness and session id (with `own` `None`, any hold).
    pub(crate) fn switch_held_by_other(
        &self,
        harness: &str,
        session: &str,
        own: Option<u64>,
    ) -> bool {
        if !self.any.load(Ordering::Acquire) {
            return false;
        }
        let index = self.index.read().expect("agent-data gate");
        index.import_held(harness, session)
            || index
                .switch
                .get(&switch_key(harness, session))
                .is_some_and(|hold| own.is_none() || hold.owner != own)
    }

    /// Whether a harness switch in this process holds chat id `session`
    /// under any harness, for a check or a move: a retire leaves such a chat
    /// stored this round, as it does a chat any other move holds.
    pub(crate) fn switch_holds_chat_id(&self, session: &str) -> bool {
        if !self.any.load(Ordering::Acquire) {
            return false;
        }
        let index = self.index.read().expect("agent-data gate");
        index.switch.keys().any(|(_, id)| id == session) || index.active_import_holds_id(session)
    }

    /// Hold every name in `names` for one switch operation, or none of them
    /// when a switch already holds any, a sticky hold included: a sticky
    /// hold ends only through a successful read of the mover's records
    /// ([`Gate::sticky_moves`], [`Gate::unstick`]). Called by
    /// [`super::Journal::hold_for_switch`] under the journal lock, after it
    /// checked that no agent-data move holds them.
    ///
    /// A chat id a retire holds in any state is refused too. The retire sets
    /// its hold before it looks, under the same journal lock, whether a move
    /// holds the chat ([`Self::switch_holds_chat_id`]), so either this hold
    /// is seen there and the retire waits for a later round, or the retire's
    /// hold is seen here and the switch is refused: never both.
    ///
    /// `None` when refused; otherwise the change to tell once the journal
    /// lock is dropped. `owner` is the switch work taking it, if any.
    pub(super) fn hold_switch(
        &self,
        names: &[(String, String)],
        kind: SwitchKind,
        to: &SessionRef,
        token: u64,
        owner: Option<u64>,
    ) -> Option<PendingChange> {
        if names
            .iter()
            .any(|(_, session)| self.retired(session).is_some())
        {
            return None;
        }
        let mut index = self.index.write().expect("agent-data gate");
        if names.iter().any(|(harness, session)| {
            index.import_held(harness, session)
                || index.switch.contains_key(&switch_key(harness, session))
        }) {
            return None;
        }
        for (harness, session) in names {
            index.switch.insert(
                switch_key(harness, session),
                SwitchHold {
                    token,
                    owner,
                    kind,
                    to: to.clone(),
                    sticky: false,
                },
            );
        }
        self.any.store(true, Ordering::Release);
        drop(index);
        Some(self.pending(|| GateChange::Names(names.to_vec())))
    }

    /// The chat names of the switch holds `which` selects.
    fn switch_names(index: &Index, which: impl Fn(&SwitchHold) -> bool) -> Vec<(String, String)> {
        index
            .switch
            .iter()
            .filter(|(_, hold)| which(hold))
            .map(|(chat, _)| chat.clone())
            .collect()
    }

    /// Tell the followers of `names` (switch holds that changed), if any.
    fn switch_changed(&self, names: Vec<(String, String)>) {
        self.tell(self.switch_pending(names));
    }

    /// The change for `names` (switch holds that changed), to tell later.
    fn switch_pending(&self, names: Vec<(String, String)>) -> PendingChange {
        if names.is_empty() {
            return PendingChange(None);
        }
        self.pending(|| GateChange::Names(names))
    }

    /// The sticky holds on any of `names`: for each, the operation's token
    /// and the chat it was moving to, whose fence names the whole move.
    pub(crate) fn sticky_moves(&self, names: &[(String, String)]) -> Vec<(u64, SessionRef)> {
        if !self.any.load(Ordering::Acquire) {
            return Vec::new();
        }
        let index = self.index.read().expect("agent-data gate");
        let mut moves: Vec<(u64, SessionRef)> = Vec::new();
        for (harness, session) in names {
            if let Some(hold) = index
                .switch
                .get(&switch_key(harness, session))
                .filter(|hold| hold.sticky)
            {
                if !moves.iter().any(|(token, _)| *token == hold.token) {
                    moves.push((hold.token, hold.to.clone()));
                }
            }
        }
        moves
    }

    /// End the sticky holds of the switch operation `token`. Only after the
    /// mover's records were read and learned, so the gate already holds what
    /// they say.
    pub(crate) fn unstick(&self, token: u64) {
        let mut index = self.index.write().expect("agent-data gate");
        let ended = Self::switch_names(&index, |hold| hold.token == token && hold.sticky);
        index
            .switch
            .retain(|_, hold| !(hold.token == token && hold.sticky));
        self.any.store(index.any(), Ordering::Release);
        drop(index);
        self.switch_changed(ended);
    }

    /// Turn the holds of the switch operation `token` into run holds, which
    /// also stop every surface from serving the names. Called under the
    /// journal lock; the caller tells the returned change after dropping it.
    pub(super) fn upgrade_switch(&self, token: u64) -> PendingChange {
        let mut index = self.index.write().expect("agent-data gate");
        for hold in index.switch.values_mut().filter(|hold| hold.token == token) {
            hold.kind = SwitchKind::Run;
        }
        let changed = Self::switch_names(&index, |hold| hold.token == token);
        drop(index);
        self.switch_pending(changed)
    }

    /// Keep the holds of the switch operation `token` after it ends, closed
    /// as run holds ([`SwitchHold::sticky`]).
    pub(super) fn stick_switch(&self, token: u64) {
        let mut index = self.index.write().expect("agent-data gate");
        for hold in index.switch.values_mut().filter(|hold| hold.token == token) {
            hold.kind = SwitchKind::Run;
            hold.sticky = true;
        }
        let changed = Self::switch_names(&index, |hold| hold.token == token);
        drop(index);
        self.switch_changed(changed);
    }

    /// Whether a session worker may save state for `key` now. Not while a
    /// harness switch's move holds its name, nor once a move on this
    /// computer recorded the name as moving or moved away: the mover owns
    /// those rows. Agent-data moves between computers are not part of this:
    /// their own steps write the state of the sessions they hold.
    pub(crate) fn save_allowed(&self, key: &SessionRef) -> bool {
        if !self.any.load(Ordering::Acquire) {
            return true;
        }
        let index = self.index.read().expect("agent-data gate");
        let switch = index
            .switch
            .get(&switch_key(&key.harness, &key.session))
            .is_some_and(|hold| hold.kind == SwitchKind::Run);
        let local = matches!(
            index.local.get(&fence_key(&key.harness, &key.session)),
            Some(LocalMove::Moving { .. } | LocalMove::Away { .. })
        );
        !switch && !local && !index.import_held(&key.harness, &key.session)
    }

    /// Whether a harness switch's `move.run` holds this name (its run hold,
    /// not a check's reservation). One atomic load when nothing is held.
    pub(crate) fn switch_runs(&self, harness: &str, session: &str) -> bool {
        if !self.any.load(Ordering::Acquire) {
            return false;
        }
        let index = self.index.read().expect("agent-data gate");
        index.import_held(harness, session)
            || index
                .switch
                .get(&switch_key(harness, session))
                .is_some_and(|hold| hold.kind == SwitchKind::Run)
    }

    /// Drop every hold of the switch operation `token`, except holds left
    /// sticky.
    pub(super) fn release_switch(&self, token: u64) {
        let mut index = self.index.write().expect("agent-data gate");
        let ended = Self::switch_names(&index, |hold| hold.token == token && !hold.sticky);
        index
            .switch
            .retain(|_, hold| hold.token != token || hold.sticky);
        self.any.store(index.any(), Ordering::Release);
        drop(index);
        self.switch_changed(ended);
    }

    /// Refuse every session: the journal could not be read.
    pub(super) fn refuse_all(&self, reason: String) {
        let mut index = self.index.write().expect("agent-data gate");
        index.unreadable = Some(reason);
        index.holds.clear();
        self.any.store(true, Ordering::Release);
        drop(index);
        self.changed(|| GateChange::All);
    }
}

/// The holds of one harness switch operation; dropping it releases them.
pub(crate) struct SwitchHoldGuard {
    gate: std::sync::Arc<Gate>,
    token: u64,
}

impl SwitchHoldGuard {
    pub(super) fn new(gate: std::sync::Arc<Gate>, token: u64) -> Self {
        Self { gate, token }
    }

    pub(crate) fn token(&self) -> u64 {
        self.token
    }

    /// Leave the holds closed after this guard goes: the operation could
    /// not read the mover's records, so nothing may be served beside a move
    /// it may have started.
    pub(crate) fn stick(self) {
        self.gate.stick_switch(self.token);
    }
}

impl Drop for SwitchHoldGuard {
    fn drop(&mut self) {
        self.gate.release_switch(self.token);
    }
}

fn source(record: &Value, runner: &str) -> Option<SessionRef> {
    Some(SessionRef::new(
        runner,
        record["source_harness"].as_str()?,
        record["source_session"].as_str()?,
    ))
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;

/// A move's claim on a chat id ([`Gate::claim_for_move`]); released on drop.
pub struct MoveClaim<'a> {
    gate: &'a Gate,
    session: String,
}

impl Drop for MoveClaim<'_> {
    fn drop(&mut self) {
        let mut claims = self.gate.move_claims.lock().expect("agent-data gate");
        if let Some(count) = claims.get_mut(&self.session) {
            *count -= 1;
            if *count == 0 {
                claims.remove(&self.session);
            }
        }
    }
}
