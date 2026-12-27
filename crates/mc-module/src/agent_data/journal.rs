//! The move journal: one private file, `agent-data/journal.json`, beside
//! `mc.db`.
//!
//! It records every cut this machine has taken part in and, per session,
//! whether a move holds it. It is the one durable source of the gate: the
//! in-memory [`Gate`] is rebuilt from it after every change and at startup,
//! so what a session is refused always matches what a restart reads back.
//!
//! A change is written to a temporary file, synced, renamed over the
//! journal, and then the folder is synced, so a crash leaves either the old
//! journal or the new one, never a mix. One lock serializes every change and
//! the gate update that goes with it. A change is a plain function over the
//! journal's contents, so the lock is never held across a door, catalog or
//! Entorhinal call or a row read; those happen before the change is made.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cortexkit_role_agent_data::refs::Refs;
use cortexkit_role_agent_data::release::ArchiveId;
use cortexkit_role_agent_data::step::Step;
use cortexkit_role_compaction::read::SessionRef;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use super::gate::Gate;

/// The journal's format name. A file naming another format is unreadable:
/// a build must never act on a journal it does not understand.
pub const FORMAT: &str = "mc-agent-data-journal/1";

/// The journal's folder, beside `mc.db`.
pub fn folder(context_db: &Path) -> PathBuf {
    context_db.with_file_name("agent-data")
}

/// The journal file for the `mc.db` at this path.
pub fn path(context_db: &Path) -> PathBuf {
    folder(context_db).join("journal.json")
}

/// Everything the journal holds. Unknown fields make the file unreadable on
/// purpose, for the same reason as an unknown format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contents {
    pub format: String,
    /// Every cut this machine took part in, by cut id. Terminal records
    /// stay, so a repeated request still finds its receipt.
    #[serde(default)]
    pub cuts: BTreeMap<String, Cut>,
    /// Every session a move has touched here.
    #[serde(default)]
    pub sessions: Vec<SessionEntry>,
}

impl Default for Contents {
    fn default() -> Self {
        Self {
            format: FORMAT.to_owned(),
            cuts: BTreeMap::new(),
            sessions: Vec::new(),
        }
    }
}

impl Contents {
    /// The entry for a session, if a move has touched it.
    pub fn session(&self, runner: &str, harness: &str, session: &str) -> Option<&SessionEntry> {
        self.sessions
            .iter()
            .find(|entry| entry.is(runner, harness, session))
    }

    /// The entry for a session, created empty when no move has touched it.
    pub fn session_mut(&mut self, runner: &str, harness: &str, session: &str) -> &mut SessionEntry {
        let index = match self
            .sessions
            .iter()
            .position(|entry| entry.is(runner, harness, session))
        {
            Some(index) => index,
            None => {
                self.sessions.push(SessionEntry {
                    runner: runner.to_owned(),
                    harness: harness.to_owned(),
                    session: session.to_owned(),
                    moving: None,
                    released: None,
                    baseline: None,
                });
                self.sessions.len() - 1
            }
        };
        &mut self.sessions[index]
    }
}

/// One cut, as this machine saw it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cut {
    pub step: Step,
    /// The data this cut moves. A ref names one piece of an agent's data a
    /// module holds, here one runner session. The set is fixed when the cut
    /// starts, and every later step of the move must name the same set.
    #[serde(default)]
    pub refs: Option<Refs>,
    /// The reply to each state-changing op, by op name, so a repeat of the
    /// same request returns the same bytes.
    #[serde(default)]
    pub receipts: BTreeMap<String, Receipt>,
    /// The snapshot digest per ref.
    #[serde(default)]
    pub snapshots: BTreeMap<String, String>,
    /// The digest of each ref's undo image, written before an install.
    #[serde(default)]
    pub undo_images: BTreeMap<String, String>,
    /// The digest of an `activate` request still being carried out; cleared
    /// once every ref is installed.
    #[serde(default)]
    pub activate_request: Option<String>,
    /// Source: where `prepare` cut each ref's session, in the order of the
    /// cut's refs. `export` admits these snapshots and `release` tombstones
    /// these sessions, so neither asks Entorhinal again, whose answer may
    /// already name the new holder by then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prepared: Vec<Prepared>,
    /// Receiver: what `import` staged for each ref, in the order of the
    /// cut's refs. `activate` installs these snapshots, so neither it nor a
    /// restart asks Entorhinal or the door again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported: Vec<Prepared>,
}

/// One ref's session and its snapshot in the session's stream: as
/// `prepare` cut it on the source, or as `import` staged it on the
/// receiver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prepared {
    pub ref_kind: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub runner: String,
    pub harness: String,
    pub session: String,
    /// The session's handle on Engram's door, the llm-runner `sessionRef`
    /// of runner, harness and session.
    pub session_ref: String,
    /// Where this cut's snapshot starts and ends in the session's stream on
    /// the door. Earlier moves of the session left the bytes before `start`.
    pub start: u64,
    pub end: u64,
    /// The SHA-256 of the stream's bytes up to `end`, which the cut seals.
    pub digest: String,
    /// The SHA-256 of the snapshot's body: the session's baseline once the
    /// snapshot is exported on the source or installed on the receiver.
    pub body: String,
}

/// A cut no op has recorded anything for yet.
impl Default for Cut {
    fn default() -> Self {
        Self {
            step: Step::None,
            refs: None,
            receipts: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            undo_images: BTreeMap::new(),
            activate_request: None,
            prepared: Vec::new(),
            imported: Vec::new(),
        }
    }
}

/// A state-changing op's request and the exact reply it was given.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub request: String,
    pub reply: String,
}

/// One session, keyed as ck-mc keys sessions: runner, harness, session id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEntry {
    pub runner: String,
    pub harness: String,
    pub session: String,
    /// The move holding the session now. While it is set the session is
    /// refused `session_moving`.
    #[serde(default)]
    pub moving: Option<Moving>,
    /// Set when the session was released to another machine or an archive.
    /// It stays while a move back or restore is staged, so aborting still
    /// refuses the session with the destination it had before.
    #[serde(default)]
    pub released: Option<Released>,
    /// The fingerprint at the last export or install. A marked digest
    /// ignores project ids; an unmarked digest is the raw snapshot body hash.
    #[serde(default)]
    pub baseline: Option<String>,
}

impl SessionEntry {
    fn is(&self, runner: &str, harness: &str, session: &str) -> bool {
        self.runner == runner && self.harness == harness && self.session == session
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Moving {
    pub cut: String,
    pub state: MovingState,
}

/// How far a move in flight has come for one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovingState {
    /// Source: `prepare` froze the session; nothing new runs for it.
    Frozen,
    /// Receiver: `import` staged the snapshot; nothing of it is live yet.
    Staged,
    /// Receiver: `activate` is installing the snapshot.
    Activating,
}

impl MovingState {
    /// The state in words, for refusals and log lines.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Frozen => "frozen",
            Self::Staged => "staged",
            Self::Activating => "being installed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Released {
    pub cut: String,
    /// The `holder` the release named: an identifier of the receiving
    /// computer's backup author, recorded as the release gave it. It is not
    /// an address, so no refusal or log line names it. Empty for an archive.
    pub holder: String,
    /// The `holderBox` the release named: the permanent box id of the
    /// computer that holds the session now. Absent when the driver sent
    /// none, and then nothing here names the computer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_box: Option<String>,
    /// The archive file's id. Absent for a release to another computer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename = "Released")]
struct ReleasedFields {
    cut: String,
    holder: String,
    #[serde(default)]
    holder_box: Option<String>,
    #[serde(default, deserialize_with = "present_archive")]
    archive: Option<ArchiveId>,
}

fn present_archive<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ArchiveId>, D::Error> {
    ArchiveId::deserialize(deserializer).map(Some)
}

impl<'de> Deserialize<'de> for Released {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ReleasedVisitor;

        impl<'de> Visitor<'de> for ReleasedVisitor {
            type Value = Released;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a release tombstone")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Released, A::Error> {
                ReleasedFields::deserialize(de::value::MapAccessDeserializer::new(map))?
                    .try_into()
                    .map_err(de::Error::custom)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Released, A::Error> {
                // Older readers also accept a positional move record. Keep
                // that shape at three fields; only named records carry archives.
                let cut = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let holder = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                let holder_box = seq.next_element()?.unwrap_or_default();
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(4, &self));
                }
                Ok(Released {
                    cut,
                    holder,
                    holder_box,
                    archive: None,
                })
            }
        }

        deserializer.deserialize_struct(
            "Released",
            &["cut", "holder", "holder_box", "archive"],
            ReleasedVisitor,
        )
    }
}

impl TryFrom<ReleasedFields> for Released {
    type Error = &'static str;

    fn try_from(fields: ReleasedFields) -> Result<Self, Self::Error> {
        if fields.archive.is_some() && (fields.holder_box.is_some() || !fields.holder.is_empty()) {
            return Err("an archive tombstone requires an empty holder and no holder_box");
        }
        Ok(Self {
            cut: fields.cut,
            holder: fields.holder,
            holder_box: fields.holder_box,
            archive: fields.archive,
        })
    }
}

impl Released {
    /// The archive id, or the receiving computer as named by its box id
    /// when the release supplied one, otherwise unnamed.
    pub fn destination(&self) -> String {
        match &self.archive {
            Some(archive) => format!("archive {}", archive.as_str()),
            None => destination(self.holder_box.as_deref()),
        }
    }
}

/// [`Released::destination`] for a box id that may be absent.
pub(super) fn destination(holder_box: Option<&str>) -> String {
    match holder_box {
        Some(holder_box) => format!("computer {holder_box}"),
        None => "another computer".to_owned(),
    }
}

/// Why a journal change was not made.
#[derive(Debug)]
pub enum ChangeError {
    /// The journal could not be read at startup. It is never overwritten,
    /// since it may hold moves only a repair can recover.
    Unreadable,
    /// The change could not be made durable; nothing changed.
    Io(io::Error),
}

impl std::fmt::Display for ChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable => f.write_str("the agent-data journal is unreadable"),
            Self::Io(error) => write!(f, "the agent-data journal could not be written: {error}"),
        }
    }
}

impl std::error::Error for ChangeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreadable => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// What [`Journal::activated_imports`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Imports {
    Read(Vec<Import>),
    /// A change was being written: read again later.
    Busy,
    /// The journal can't be read.
    Unreadable(String),
}

/// One session an activated import installed, with the ref of its move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    pub ref_kind: String,
    pub reference: String,
    pub runner: String,
    pub harness: String,
    pub session: String,
}

/// The journal and its gate.
#[derive(Debug)]
pub struct Journal {
    /// Where the journal lives; `None` keeps it in memory only, for a
    /// module with no data folder (tests).
    path: Option<PathBuf>,
    /// The journal lock, over the contents as last made durable. `None`
    /// when the file could not be read.
    contents: Mutex<Option<Contents>>,
    gate: Arc<Gate>,
}

impl Journal {
    /// A journal kept in memory only, holding nothing.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            contents: Mutex::new(Some(Contents::default())),
            gate: Arc::default(),
        }
    }

    /// Read the journal at `path`. A missing file is an empty journal. A
    /// file that cannot be read or parsed makes every session refused and
    /// every change refused: treating it as empty would serve sessions a
    /// move still holds.
    pub fn load(path: PathBuf) -> Self {
        let gate = Arc::new(Gate::default());
        let contents = match read(&path) {
            Ok(contents) => {
                // Nothing follows a gate that is still being made.
                gate.tell(gate.rebuild(&contents));
                Some(contents)
            }
            Err(reason) => {
                tracing::error!(
                    journal = %path.display(),
                    %reason,
                    "ck-mc: the agent-data move journal cannot be read; every session is refused session_moving until it is repaired or restored from a backup"
                );
                gate.refuse_all(reason);
                None
            }
        };
        Self {
            path: Some(path),
            contents: Mutex::new(contents),
            gate,
        }
    }

    /// The folder of a cut's files, beside this journal. `None` for a journal
    /// kept in memory, whose cuts have no files.
    pub(super) fn cut_folder(&self, cut: &str) -> Option<PathBuf> {
        Some(self.path.as_ref()?.parent()?.join("cuts").join(cut))
    }

    /// Name, at startup, every session a move still holds and what has to
    /// happen for it to be served again. `agent_data` says whether this
    /// build serves moves: without it, a session a move holds stays refused
    /// until a build that does aborts or finishes the move.
    pub fn log_held(&self, agent_data: bool) {
        if let Some(contents) = self.contents() {
            log_held(&contents, agent_data);
        }
    }

    /// The gate every surface checks.
    pub fn gate(&self) -> &Arc<Gate> {
        &self.gate
    }

    /// A copy of the contents, or `None` when the journal is unreadable.
    pub fn contents(&self) -> Option<Contents> {
        self.contents.lock().expect("agent-data journal").clone()
    }

    /// What the journal file on disk holds now, which can be newer than the
    /// copy in memory: a failed journal write may already have renamed the new
    /// file into place before it reported a sync failure. A caller that
    /// decides whether to keep a chat's outgoing hold record in `mc.db`
    /// reads this, so a hold the file already records is not dropped.
    pub(super) fn durable_contents(&self) -> Option<Contents> {
        match &self.path {
            Some(path) => read(path).ok(),
            None => self.contents(),
        }
    }

    /// The receiving cut holding this chat name. The offline mover uses
    /// this to give the same refusal as a claim found at its write boundary.
    pub(super) fn incoming_cut(&self, harness: &str, session: &str) -> Option<String> {
        let current = self.contents.lock().expect("agent-data journal");
        current.as_ref()?.sessions.iter().find_map(|entry| {
            let moving = entry.moving.as_ref()?;
            (entry.harness == harness
                && entry.session == session
                && matches!(moving.state, MovingState::Staged | MovingState::Activating))
            .then(|| moving.cut.clone())
        })
    }

    /// Only an incoming cut may wait behind a local move that already owns
    /// the chat. A freeze or tombstone under another runner is still a hold.
    pub(super) fn only_incoming(&self, harness: &str, session: &str) -> bool {
        let current = self.contents.lock().expect("agent-data journal");
        let Some(contents) = current.as_ref() else {
            return false;
        };
        let mut incoming = false;
        for entry in contents
            .sessions
            .iter()
            .filter(|entry| entry.harness == harness && entry.session == session)
        {
            if entry.released.is_some() {
                return false;
            }
            match entry.moving.as_ref().map(|moving| moving.state) {
                Some(MovingState::Frozen) => return false,
                Some(MovingState::Staged | MovingState::Activating) => incoming = true,
                None => {}
            }
        }
        incoming
    }

    /// Hold the chats named `names` (harness and session id) for one
    /// harness switch operation, under the journal lock, so that an
    /// agent-data freeze or install of the same chat, which checks
    /// [`Gate::switch_held`] under this lock, and this hold never both win.
    /// `None` when another holder has any of them: an agent-data move in
    /// flight on any runner of the name, another switch operation, or a
    /// journal that can't be read (which may name any chat). The service
    /// itself holds through [`Self::hold_for_switch_by`]; tests hold here.
    #[cfg(test)]
    pub(crate) fn hold_for_switch(
        &self,
        names: &[(String, String)],
        kind: super::gate::SwitchKind,
        to: &cortexkit_role_compaction::read::SessionRef,
    ) -> Option<super::gate::SwitchHoldGuard> {
        self.hold_for_switch_by(names, kind, to, None)
    }

    /// [`Self::hold_for_switch`], for the harness switch's piece of work
    /// `owner`: its hold is marked as that work's, so a later call under the
    /// work's own key does not count it as another operation's
    /// ([`Self::held_against_switch_except`]).
    pub(crate) fn hold_for_switch_by(
        &self,
        names: &[(String, String)],
        kind: super::gate::SwitchKind,
        to: &cortexkit_role_compaction::read::SessionRef,
        owner: Option<u64>,
    ) -> Option<super::gate::SwitchHoldGuard> {
        static TOKENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let (token, pending) = {
            let current = self.contents.lock().expect("agent-data journal");
            let contents = current.as_ref()?;
            let moving = contents.sessions.iter().any(|entry| {
                entry.moving.is_some()
                    && names.iter().any(|(harness, session)| {
                        &entry.harness == harness && &entry.session == session
                    })
            });
            if moving {
                return None;
            }
            let token = TOKENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (token, self.gate.hold_switch(names, kind, to, token, owner)?)
        };
        // The hold is in the gate already; its followers learn of it once
        // the journal lock is released.
        self.gate.tell(pending);
        Some(super::gate::SwitchHoldGuard::new(
            Arc::clone(&self.gate),
            token,
        ))
    }

    /// Whether [`Self::hold_for_switch`] would refuse `names` now, without
    /// taking a hold: an agent-data move in flight on any runner of a name,
    /// a switch operation holding one, or a journal that can't be read. A
    /// switch operation that takes no hold of its own (`wrapup.start`) asks
    /// this, so it refuses `chat_held` exactly where `move.check` would.
    pub(crate) fn held_against_switch(&self, names: &[(String, String)]) -> bool {
        self.held_against_switch_except(names, None)
    }

    /// Reserve a legacy import under the same lock used by a freeze, an
    /// install and a harness switch. `read` makes only indexed record lookups;
    /// list reads, snapshots, and all writes run after the lock is released.
    pub(crate) fn admit_import<T>(
        &self,
        source: super::gate::import_holds::ChatName,
        key: &str,
        read: impl FnOnce() -> Result<
            (T, Option<super::gate::import_holds::ImportClaim>),
            cortexkit_role_compaction::wire::Refusal,
        >,
    ) -> Result<
        (T, Option<super::gate::import_holds::ImportGuard>),
        cortexkit_role_compaction::wire::Refusal,
    > {
        use super::gate::import_holds::chat_held;
        let current = self.contents.lock().expect("agent-data journal");
        let (decision, claim) = read()?;
        let Some(claim) = claim else {
            return Ok((decision, None));
        };
        let contents = current.as_ref().ok_or_else(chat_held)?;
        if contents.sessions.iter().any(|entry| {
            entry.moving.is_some()
                && ((entry.harness == source.0 && entry.session == source.1)
                    || claim.names_id(&entry.session))
        }) {
            return Err(chat_held());
        }
        let (guard, pending) = self
            .gate
            .hold_import(source, key, claim)
            .ok_or_else(chat_held)?;
        drop(current);
        self.gate.tell(pending);
        Ok((decision, Some(guard)))
    }

    /// [`Self::held_against_switch`], leaving out the hold the harness
    /// switch's piece of work `own` took, if any: that work is the call's
    /// own, not another operation.
    pub(crate) fn held_against_switch_except(
        &self,
        names: &[(String, String)],
        own: Option<u64>,
    ) -> bool {
        let current = self.contents.lock().expect("agent-data journal");
        let Some(contents) = current.as_ref() else {
            return true;
        };
        contents.sessions.iter().any(|entry| {
            entry.moving.is_some()
                && names.iter().any(|(harness, session)| {
                    &entry.harness == harness && &entry.session == session
                })
        }) || names
            .iter()
            .any(|(harness, session)| self.gate.switch_held_by_other(harness, session, own))
    }

    /// Turn a switch operation's holds into run holds, under the journal
    /// lock, so no agent-data step sees the names between the two kinds.
    pub(crate) fn upgrade_switch(&self, guard: &super::gate::SwitchHoldGuard) {
        let pending = {
            let _lock = self.contents.lock().expect("agent-data journal");
            self.gate.upgrade_switch(guard.token())
        };
        self.gate.tell(pending);
    }

    /// Every session an activated import installed on this machine, with
    /// the ref of its move: a read-only look under the journal lock. A
    /// change being made holds that lock from its read to its gate update,
    /// so this never sees one half done; while one is being made it answers
    /// [`Imports::Busy`] instead of waiting. A cut that was aborted, or
    /// staged and not activated, installed nothing and is not listed. A
    /// finished cut stays in the journal for good, so a listed session tells
    /// what a move's ref stood for, not that an import still holds the chat.
    pub fn activated_imports(&self) -> Imports {
        let contents = match self.contents.try_lock() {
            Ok(contents) => contents,
            Err(std::sync::TryLockError::WouldBlock) => return Imports::Busy,
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Imports::Unreadable("the journal lock is poisoned".into())
            }
        };
        let Some(contents) = contents.as_ref() else {
            return Imports::Unreadable("the move journal cannot be read".into());
        };
        Imports::Read(
            contents
                .cuts
                .values()
                .filter(|cut| cut.step == Step::Activated)
                .flat_map(|cut| cut.imported.iter())
                .map(|one| Import {
                    ref_kind: one.ref_kind.clone(),
                    reference: one.reference.clone(),
                    runner: one.runner.clone(),
                    harness: one.harness.clone(),
                    session: one.session.clone(),
                })
                .collect(),
        )
    }

    /// Every session an activated cut installed on this machine that no
    /// later move released from it: a look under the journal lock. Empty
    /// when the journal can't be read, whose gate refuses every session.
    pub(crate) fn installed_sessions(&self) -> Vec<SessionRef> {
        let current = self.contents.lock().expect("agent-data journal");
        let Some(contents) = current.as_ref() else {
            return Vec::new();
        };
        contents
            .cuts
            .values()
            .filter(|cut| cut.step == Step::Activated)
            .flat_map(|cut| cut.imported.iter())
            .filter(|one| {
                contents
                    .session(&one.runner, &one.harness, &one.session)
                    .is_none_or(|entry| entry.released.is_none())
            })
            .map(|one| SessionRef::new(&one.runner, &one.harness, &one.session))
            .collect()
    }

    /// The sessions among `names` (`(harness, session)`) whose data a move
    /// has put into a stream of theirs on Engram's door. One that was
    /// released is left out: its stream feeds another machine or an archive.
    pub(crate) fn streamed(&self, names: &[(String, String)]) -> Vec<SessionRef> {
        let current = self.contents.lock().expect("agent-data journal");
        let Some(contents) = current.as_ref() else {
            return Vec::new();
        };
        contents
            .sessions
            .iter()
            .filter(|entry| entry.released.is_none())
            .filter(|entry| {
                names.iter().any(|(harness, session)| {
                    *harness == entry.harness && *session == entry.session
                })
            })
            .map(|entry| SessionRef::new(&entry.runner, &entry.harness, &entry.session))
            .collect()
    }

    /// Run `look` while holding the journal lock, so the Gate's move holds
    /// it reads are the journal's as last made durable, and no change is
    /// half made.
    ///
    /// This is one half of the order between a retire and a move that
    /// would stage a chat (a restore's `import`, a move-in). The retire
    /// first sets its hold on the chat id in the Gate, then looks whether a
    /// move holds the chat through this lock
    /// ([`crate::retire::ModuleHost`]'s `frozen`). The import's journal
    /// edit runs under the same lock and, before it records the chat
    /// staged, checks the retire's hold (`receiver::import`). So either the
    /// edit ran first, and the retire's look sees the move and the retire
    /// waits for a later round; or the hold was set first, and the edit
    /// refuses, removes the file it staged and records nothing. Lock order:
    /// this lock first, then the Gate's own locks; nothing takes this lock
    /// while it holds a Gate lock.
    pub fn under_lock<R>(&self, look: impl FnOnce() -> R) -> R {
        let _held = self.contents.lock().expect("agent-data journal");
        look()
    }

    /// Make one change durable, then update the gate to match. The lock is
    /// held from reading the current contents until the gate is updated, so
    /// two changes never lose each other, whichever cuts they touch. If the
    /// write fails, neither the journal nor the gate changes.
    pub fn change<R>(&self, edit: impl FnOnce(&mut Contents) -> R) -> Result<R, ChangeError> {
        self.try_change(|next| Ok::<_, std::convert::Infallible>(edit(next)))
            .map(|result| result.unwrap())
    }

    /// Validate and edit under one lock; a refused edit must leave neither
    /// a receipt nor a tentative change to the session gate.
    pub(crate) fn try_change<R, E>(
        &self,
        edit: impl FnOnce(&mut Contents) -> Result<R, E>,
    ) -> Result<Result<R, E>, ChangeError> {
        let (result, pending) = {
            let mut current = self.contents.lock().expect("agent-data journal");
            let Some(contents) = current.as_ref() else {
                return Err(ChangeError::Unreadable);
            };
            let mut next = contents.clone();
            let result = match edit(&mut next) {
                Ok(result) => result,
                Err(error) => return Ok(Err(error)),
            };
            if next == *contents {
                return Ok(Ok(result));
            }
            if let Some(path) = &self.path {
                write(path, &next).map_err(ChangeError::Io)?;
            }
            let pending = self.gate.rebuild(&next);
            *current = Some(next);
            (result, pending)
        };
        // The gate matches the journal already; its followers learn of the
        // change once the journal lock is released.
        self.gate.tell(pending);
        Ok(Ok(result))
    }
}

pub(crate) fn read(path: &Path) -> Result<Contents, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Contents::default()),
        Err(error) => return Err(error.to_string()),
    };
    parse(&bytes)
}

/// A restore leaves the previous move's files in undo. Carry only the
/// releases: an in-progress move cannot resume against the backup's rows.
pub(crate) fn read_releases(previous_db: &Path) -> Vec<SessionEntry> {
    let previous = path(previous_db);
    match ordinary_journal_path(&previous)
        .map_err(|error| error.to_string())
        .and_then(|()| read(&previous))
    {
        Ok(contents) => contents
            .sessions
            .into_iter()
            .filter(|entry| entry.released.is_some())
            .collect(),
        Err(error) => {
            tracing::warn!(journal = %previous.display(), %error, "ck-mc: the previous move journal cannot be read; ignoring its contents");
            Vec::new()
        }
    }
}

pub(crate) fn carry_releases(
    restored_db: &Path,
    releases: &[SessionEntry],
    use_restored_baseline: impl Fn(&SessionEntry) -> bool,
) -> Result<(), ChangeError> {
    if releases.is_empty() {
        return Ok(());
    }
    let restored = path(restored_db);
    ordinary_journal_path(&restored).map_err(ChangeError::Io)?;
    let journal = Journal::load(restored);
    journal.change(|next| {
        for old in releases {
            let entry = next.session_mut(&old.runner, &old.harness, &old.session);
            entry.released.clone_from(&old.released);
            entry.baseline = if use_restored_baseline(old) {
                None
            } else {
                old.baseline.clone()
            };
        }
    })
}

fn ordinary_journal_path(path: &Path) -> io::Result<()> {
    let folder = path.parent().expect("a move journal has a folder");
    for (name, directory) in [(folder, true), (path, false)] {
        match std::fs::symlink_metadata(name) {
            Ok(meta) if (directory && meta.is_dir()) || (!directory && meta.is_file()) => (),
            Ok(_) => {
                return Err(io::Error::other(
                    "the journal path is not a regular file in a directory",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Contents, String> {
    let contents: Contents = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if contents.format != FORMAT {
        return Err(format!(
            "format {:?}, this build reads {FORMAT:?}",
            contents.format
        ));
    }
    Ok(contents)
}

/// Write the whole journal: temporary file, sync, rename, folder sync.
fn write(path: &Path, contents: &Contents) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(contents).map_err(io::Error::other)?;
    // The folder may predate this build with wider permissions; it holds
    // session snapshots too, so it is kept owner-only like the logs.
    if let Some(folder) = path.parent().filter(|folder| folder.exists()) {
        let report = crate::private_permissions::tighten_tree(folder);
        if report.failures > 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("cannot make {} private", folder.display()),
            ));
        }
    }
    crate::private_permissions::write_file_atomic(path, &bytes)?;
    sync_folder(path)
}

/// Make the rename itself durable. Windows has no folder handle to sync here;
/// the atomic write asks for a write-through rename there instead.
fn sync_folder(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(folder) = path.parent() {
        std::fs::File::open(folder)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn log_held(contents: &Contents, agent_data: bool) {
    for entry in &contents.sessions {
        let session = format!("{}/{}/{}", entry.runner, entry.harness, entry.session);
        match (&entry.moving, &entry.released) {
            (Some(moving), _) if agent_data => tracing::warn!(
                session = %session,
                cut = %moving.cut,
                state = moving.state.describe(),
                "ck-mc: session: the agent-data cut is in progress; refusing session_moving until Entorhinal aborts or finishes the move"
            ),
            (Some(moving), _) => tracing::warn!(
                session = %session,
                cut = %moving.cut,
                state = moving.state.describe(),
                "ck-mc: session: the agent-data cut is in progress; refusing session_moving until a build with agent-data moves enabled aborts or finishes the move"
            ),
            (None, Some(released)) => tracing::info!(
                session = %session,
                cut = %released.cut,
                holder_box = released.holder_box.as_deref(),
                destination = %released.destination(),
                "ck-mc: session: released by an agent-data cut and refused session_moved here; a move back or a restore can serve it here again"
            ),
            (None, None) => {}
        }
    }
}

#[cfg(test)]
#[path = "journal_imports_tests.rs"]
mod imports_tests;

#[cfg(test)]
#[path = "journal_broadcast_tests.rs"]
mod broadcast_tests;
