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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalMoveHold {
    Moving,
    Away,
}

impl LocalMoveHold {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Moving => SESSION_MOVING,
            Self::Away => SESSION_MOVED,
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

#[derive(Debug, Default)]
struct Index {
    /// Set when the journal could not be read: every session is refused,
    /// because an unread journal may name any of them.
    unreadable: Option<String>,
    /// By session id; a session id is shared by few (runner, harness) pairs.
    holds: HashMap<String, Vec<Hold>>,
    /// Keyed exactly as in context.db. Only outgoing records count as holds.
    local: HashMap<String, LocalMove>,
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

    fn local_refusal(&self, harness: &str, session: &str) -> Result<(), Gated> {
        let key = fence_key(harness, session);
        let moving = |to: &SessionRef| {
            Gated {
            code: SESSION_MOVING,
            cut: None,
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
        for _ in 0..16 {
            match self.local.get(next) {
                Some(LocalMove::In(to)) => {
                    return Err(Gated {
                        code: SESSION_MOVED,
                        cut: None,
                        message: format!(
                            "Chat {harness}/{session} moved to {}/{} on this computer.",
                            to.harness, to.session
                        ),
                        detail: Some(json!({"moved_to": to})),
                    });
                }
                Some(LocalMove::Away { next: later, .. }) => next = later,
                Some(LocalMove::Moving { to }) => return Err(moving(to)),
                None => break,
            }
        }
        if !warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                %harness,
                %session,
                "ck-mc: session: local move chain is broken or exceeds 16 hops; its destination is unknown"
            );
        }
        Err(Gated {
            code: SESSION_MOVED,
            cut: None,
            message: format!("Chat {harness}/{session} moved away on this computer."),
            detail: Some(json!({})),
        })
    }
}

#[derive(Debug, Default)]
pub struct Gate {
    /// False while the journal is readable and neither it nor local moves
    /// hold a session, so a check is this one load and nothing else.
    any: AtomicBool,
    index: RwLock<Index>,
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
    /// shares: `context.db` keys a session's rows by harness and session id
    /// alone, so any entry with that harness and session id refuses it.
    pub fn check_any_runner(&self, harness: &str, session: &str) -> Result<(), Gated> {
        self.check_with(harness, session, None, true)
    }

    /// The harness and session id of every session a move holds, for a
    /// read that lists sessions, or rows of many sessions, instead of
    /// naming one: it leaves out each session [`Self::check_any_runner`]
    /// refuses. `None` while the journal can't be read, which holds every
    /// session.
    pub fn held_sessions(&self) -> Option<Vec<(String, String)>> {
        if !self.any.load(Ordering::Acquire) {
            return Some(Vec::new());
        }
        let index = self.index.read().expect("agent-data gate");
        if index.unreadable.is_some() {
            return None;
        }
        Some(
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
                .collect(),
        )
    }

    fn check_with(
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
                detail: None,
            });
        }
        let Some(hold) = index.holds.get(session).and_then(|holds| {
            holds.iter().find(|hold| {
                hold.harness == harness && runner.is_none_or(|runner| hold.runner == runner)
            })
        }) else {
            return if local {
                index.local_refusal(harness, session)
            } else {
                Ok(())
            };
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
        held
    }

    /// Rebuild from the journal's contents. Called under the journal lock,
    /// after the change it reflects is durable.
    pub(super) fn rebuild(&self, contents: &Contents) {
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
        let mut index = self.index.write().expect("agent-data gate");
        index.unreadable = None;
        index.holds = holds;
        let any = !index.holds.is_empty()
            || index
                .local
                .values()
                .any(|entry| matches!(entry, LocalMove::Away { .. } | LocalMove::Moving { .. }));
        self.any.store(any, Ordering::Release);
    }

    /// Refuse every session: the journal could not be read.
    pub(super) fn refuse_all(&self, reason: String) {
        let mut index = self.index.write().expect("agent-data gate");
        index.unreadable = Some(reason);
        index.holds.clear();
        self.any.store(true, Ordering::Release);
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
