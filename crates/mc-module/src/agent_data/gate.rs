//! The in-memory gate: which sessions a move holds, rebuilt from the journal
//! after every change and at startup.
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

/// The refusal for a session a move holds on this machine: frozen at the
/// source, staged or being installed at the receiver. Every session also
/// gets it while the journal cannot be read.
pub const SESSION_MOVING: &str = "session_moving";
/// The refusal for a session released to another machine or an archive.
pub const SESSION_MOVED: &str = "session_moved";

/// Why a session is not served.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gated {
    /// [`SESSION_MOVING`] or [`SESSION_MOVED`].
    pub code: &'static str,
    /// The cut that holds the session; `None` only when the journal is
    /// unreadable, so no cut is known.
    pub cut: Option<String>,
    pub message: String,
    /// The chat id is held by a retire of its agent, not by a move.
    pub retired: bool,
    /// `{"cut": ...}` for a moving session. For a moved one, `{"holder":
    /// ...}` naming the receiving computer's box id when the release named
    /// one, and `{}` when it named none. `{"archive": ...}` for an archived
    /// session. Nothing for an unreadable journal.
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

#[derive(Debug, Default)]
struct Index {
    /// Set when the journal could not be read: every session is refused,
    /// because an unread journal may name any of them.
    unreadable: Option<String>,
    /// By session id; a session id is shared by few (runner, harness) pairs.
    holds: HashMap<String, Vec<Hold>>,
}

/// How a retire of its agent holds a chat id, under every runner and
/// harness ([`crate::retire`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retired {
    /// The retire is deciding whether the chat is all the retired agent's;
    /// it may still be left stored and served again.
    Deciding,
    /// Its rows are being deleted.
    Deleting,
    /// Its rows are gone: the chat id is closed on this computer for ever.
    Deleted,
}

impl Retired {
    fn name(self) -> &'static str {
        match self {
            Retired::Deciding => "deciding",
            Retired::Deleting => "deleting",
            Retired::Deleted => "deleted",
        }
    }
}

#[derive(Debug, Default)]
pub struct Gate {
    /// False while the journal was read and names no held session, so a
    /// check is this one load and nothing else.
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
        self.check_with(&key.harness, &key.session, Some(&key.runner))
    }

    /// The same, for a read that names no runner or reads rows every runner
    /// shares: `context.db` keys a session's rows by harness and session id
    /// alone, so any entry with that harness and session id refuses it.
    pub fn check_any_runner(&self, harness: &str, session: &str) -> Result<(), Gated> {
        self.check_with(harness, session, None)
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
        held.extend(index.holds.iter().flat_map(|(session, holds)| {
            holds
                .iter()
                .map(move |hold| (hold.harness.clone(), session.clone()))
        }));
        Some(held)
    }

    fn check_with(&self, harness: &str, session: &str, runner: Option<&str>) -> Result<(), Gated> {
        self.check_moves(harness, session, runner)?;
        self.check_retired(session)
    }

    /// Whether an unfinished move holds chat id `session` under any runner
    /// or harness: `Err` with [`SESSION_MOVING`] when one does or the journal
    /// can't be read, with [`SESSION_MOVED`] when it was released elsewhere.
    /// Retire holds are ignored.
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
            match self.check_moves(&harness, session, None) {
                Ok(()) => {}
                Err(gated) if gated.code == SESSION_MOVED => moved = Some(gated),
                Err(gated) => return Err(gated),
            }
        }
        moved.map_or(Ok(()), Err)
    }

    /// Every chat id a retire holds (deciding, being deleted, deleted or
    /// parked), for a read that lists rows of many chats: it leaves them
    /// out. Empty, without a lock, while nobody is retired.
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

    /// Hold chat id `session` for a retire, under every runner and harness.
    pub fn hold_retired(&self, session: &str, state: Retired) {
        self.retired
            .write()
            .expect("agent-data gate")
            .insert(session.to_owned(), state);
        self.any_retired.store(true, Ordering::Release);
    }

    /// Start a retire's decision about chat id `session`: hold it
    /// ([`Retired::Deciding`]) unless a move's prepare is working on it.
    /// Returns whether it is held.
    pub fn try_hold_deciding(&self, session: &str) -> bool {
        let mut retired = self.retired.write().expect("agent-data gate");
        if self
            .move_claims
            .lock()
            .expect("agent-data gate")
            .contains_key(session)
        {
            return false;
        }
        retired
            .entry(session.to_owned())
            .or_insert(Retired::Deciding);
        self.any_retired.store(true, Ordering::Release);
        true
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
        let mut retired = self.retired.write().expect("agent-data gate");
        if retired.get(session) == Some(&Retired::Deciding) {
            retired.remove(session);
        }
        self.any_retired
            .store(!retired.is_empty(), Ordering::Release);
    }

    fn check_moves(&self, harness: &str, session: &str, runner: Option<&str>) -> Result<(), Gated> {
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
            return Ok(());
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
        let any = !holds.is_empty();
        *self.index.write().expect("agent-data gate") = Index {
            unreadable: None,
            holds,
        };
        self.any.store(any, Ordering::Release);
    }

    /// Refuse every session: the journal could not be read.
    pub(super) fn refuse_all(&self, reason: String) {
        *self.index.write().expect("agent-data gate") = Index {
            unreadable: Some(reason),
            holds: HashMap::new(),
        };
        self.any.store(true, Ordering::Release);
    }
}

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
