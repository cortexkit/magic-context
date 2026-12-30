//! Durable state owned by one computer. Credit is evidence about the hub,
//! not a second version of the row; revoking it never discards the version.

use std::collections::BTreeMap;

use crate::{
    wire::{Carried, FileRef, Position},
    Version,
};

/// A durable observation of a shared version on the hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credit {
    /// Seen in the mailbox at this number, on the store's present line.
    Message(u64),
    /// Seen in this immutable full set.
    File(String),
}

/// The two retained versions of one row. A private overlay must not hide the
/// best exportable version from the full-set writer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    /// The best version that is allowed to leave.
    pub shared: Option<Version>,
    /// None means the shared version must be published again.
    pub credit: Option<Credit>,
    /// The best local-only version, if it is above the shared version.
    pub private: Option<Version>,
}

impl Row {
    /// The version to project to the local tables, regardless of permission
    /// to share it. A reviewed removal hides only the listed computers' copies.
    pub fn winner(&self) -> Option<&Version> {
        self.private.as_ref().or(self.shared.as_ref())
    }

    /// Install a newly captured immutable local edit and preserve any shared
    /// version under a private edit. The store adapter commits the local edit
    /// and this update in the same transaction.
    pub fn local(&mut self, version: Version, may_leave: bool) {
        if may_leave {
            self.merge(version, None);
        } else if self.winner().is_none_or(|old| old.rank() < version.rank()) {
            self.private = Some(version);
        }
    }

    /// Note the shared copy received from the mailbox or a file. A lesser
    /// copy cannot settle a publication of our own higher version.
    pub fn merge(&mut self, version: Version, credit: Option<Credit>) {
        let rank = version.rank();
        if self
            .shared
            .as_ref()
            .is_some_and(|shared| shared.rank() > rank)
        {
            return;
        }
        if self
            .shared
            .as_ref()
            .is_none_or(|shared| shared.rank() < rank)
        {
            self.shared = Some(version);
            self.credit = credit;
        } else if credit.is_some() {
            self.credit = credit;
        }
        if self
            .private
            .as_ref()
            .is_some_and(|private| private.rank() <= rank)
        {
            self.private = None;
        }
    }

    /// Keep a suffix credit only when its numbers are comparable to this
    /// file. A file credit survives only when the file proved it again.
    pub fn reconcile(&mut self, file: &str, at: u64, new_line: bool) {
        if !confirmed(&self.credit, file, at, new_line) {
            self.credit = None;
        }
    }
}

fn confirmed(credit: &Option<Credit>, file: &str, at: u64, new_line: bool) -> bool {
    match credit {
        Some(Credit::File(source)) => source == file,
        Some(Credit::Message(number)) => !new_line && *number > at,
        None => false,
    }
}

/// Opaque message evidence plus local status. Once opened, the decoded
/// versions are retained with the usual row credits until a file replaces it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RememberedMessage {
    /// The original contents and opening coordinates.
    pub message: Carried,
    /// Where this store most recently found these exact bytes. Without
    /// credit it forwards them even if the current full set is opaque.
    pub source: Option<Credit>,
    /// Whether its versions have been merged, so it needn't be written again.
    pub opened: bool,
}

/// The current store cursor and the small recovery markers needed alongside
/// the retained rows. Written together with the affected rows in a transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// Current head lineage, absent before a first checkpoint.
    pub line: Option<String>,
    /// The active mailbox creation time at the last successful check.
    pub created: Option<u64>,
    /// Most recent public head observed, even if its body stayed opaque.
    pub head_seen: Option<HeadSeen>,
    /// Last covered or consumed mailbox message.
    pub position: Position,
    /// Exact full set whose merge finished locally.
    pub merged: Option<FileRef>,
    /// File whose credit updates may be only partly committed. After an
    /// interrupted merge, an opaque head cannot validate that partial credit.
    pub merging: Option<FileRef>,
    /// The observed base and mailbox in a recovery attempt; persists across
    /// stops so a repeated check does not reset a partially reread suffix.
    pub recovery: Option<Recovery>,
    /// A partially repaired opaque lineage must not rewind the reader on
    /// every check merely because its current head still fails the bounds.
    pub opaque_rewind: Option<Recovery>,
    /// When we first saw an inaccessible head, measured on this computer.
    pub inaccessible: Option<(String, i64)>,
    /// The reader observed a message that failed with a key it holds.
    pub broken_message: bool,
    /// The local reader detected confirmed damage to a current part.
    pub damaged_file: bool,
    /// Upload and fenced cleanup could not make space for the next file.
    pub file_full: bool,
    /// Newest settlement receipts, bounded independently of the mailbox size.
    pub settled: Vec<String>,
}

/// A clear head witness retained while waiting for an unavailable key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadSeen {
    /// Mailbox creation time in this observation.
    pub created: u64,
    /// The line advertised by this head.
    pub line: String,
    /// Id tested against the next head's ancestor list.
    pub file: String,
}

/// Store's durable identity for a rewind through a forked or newly made mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    /// Public file id of the head being repaired, if present.
    pub head: Option<String>,
    /// The active mailbox creation time.
    pub created: u64,
}

/// Read transaction result for a prospective full set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Cursor and exact base file, obtained in the same transaction as the rows.
    pub state: State,
    /// All versions that may leave, not built from the visible row projection.
    pub versions: Vec<Version>,
    /// Messages that are still opaque here.
    pub carried: Vec<Carried>,
}

/// A transaction marrying cursor progress or file credit to the data it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    /// Update only replication metadata, without touching any rows.
    State(State),
    /// Merge a single message and advance its cursor together.
    Read {
        /// Position after the message.
        position: Position,
        /// The name of these sealed bytes, not of this publication attempt.
        digest: String,
        /// Rows decoded from the mailbox envelope.
        versions: Vec<Version>,
        /// Evidence to retain if the reader could not decode the envelope.
        carried: Option<RememberedMessage>,
        /// Whether the envelope was malformed with an available key.
        broken: bool,
    },
    /// Apply a bounded batch from a file, or reapply an opened carried message.
    Merge {
        /// The hub observation being recorded for the batch.
        source: Option<Credit>,
        /// Decoded immutable rows.
        versions: Vec<Version>,
        /// Carried messages found in or opened for this batch.
        carried: Vec<RememberedMessage>,
    },
    /// Revoke unsupported credits for a bounded set of row ids.
    Reconcile {
        /// The ids selected in stable order by `Store::row_ids`.
        ids: Vec<String>,
        /// Exact names of carried envelopes to reconcile by the same rule.
        carried: Vec<String>,
        /// The file whose already applied rows must retain their credit.
        file: String,
        /// Its coverage boundary.
        at: u64,
        /// Whether numbers of prior message credits are incomparable.
        new_line: bool,
    },
    /// A successfully merged file confirms these envelopes are settled.
    ConfirmSettled(Vec<String>),
}

/// Store error; a failed write must leave either the old or the complete new
/// transaction visible on reopen, never a partial cursor/row update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unavailable;

/// Durable store operations. Applications can edit rows between steps, but
/// at most one replica engine drives a particular physical store at a time.
pub trait Store {
    /// Freeze a local edit only if its author's read still names the visible
    /// version. In particular a leased run must not stamp edits based on a
    /// different row version. None expects that no row exists yet.
    fn commit_local(
        &mut self,
        expected: Option<crate::Rank>,
        version: Version,
        may_leave: bool,
    ) -> Result<bool, Unavailable>;

    /// Read replication metadata without scanning the rows.
    fn state(&mut self) -> Result<State, Unavailable>;

    /// Read a bounded number of uncredited, exportable versions to send.
    fn pending(&mut self, limit: usize) -> Result<Vec<Version>, Unavailable>;

    /// Read the currently remembered messages, including which ones opened.
    fn carried(&mut self) -> Result<Vec<RememberedMessage>, Unavailable>;

    /// Count locally retained private overlays for the health report.
    fn private_count(&mut self) -> Result<usize, Unavailable>;

    /// Read at most `limit` ids after the exclusive `after` id, in stable order.
    fn row_ids(&mut self, after: Option<&str>, limit: usize) -> Result<Vec<String>, Unavailable>;

    /// Read rows, carried messages, base file and position in one transaction.
    fn snapshot(&mut self) -> Result<Snapshot, Unavailable>;

    /// Apply one atomic state change. Never derive version content from local
    /// table columns while applying a message or synthesizing a file.
    fn apply(&mut self, update: Update) -> Result<(), Unavailable>;
}

/// Transactional in-memory store for replaying live replication in tests. A
/// clone can model stopping and reopening, restoring, or copying a store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryStore {
    /// Rows retained by global id, for inspecting a simulation or editing it.
    pub rows: BTreeMap<String, Row>,
    state: State,
    carried: BTreeMap<String, RememberedMessage>,
    #[cfg(test)]
    pub(crate) interrupt_after: Option<usize>,
}

impl MemoryStore {
    fn settle(&mut self, id: String) {
        remember(&mut self.state.settled, id);
    }

    fn merge(
        &mut self,
        source: Option<Credit>,
        versions: Vec<Version>,
        carried: Vec<RememberedMessage>,
    ) {
        for version in versions {
            self.rows
                .entry(version.id().to_owned())
                .or_default()
                .merge(version, source.clone());
        }
        for mut entry in carried {
            let digest = entry.message.digest();
            if let Some(old) = self.carried.get(&digest) {
                entry.opened |= old.opened;
                entry.message.since = entry.message.since.min(old.message.since);
            }
            entry.opened |= self.state.settled.contains(&digest);
            if entry.opened {
                self.settle(digest.clone());
            }
            self.carried.insert(digest, entry);
        }
    }
}

impl Store for MemoryStore {
    fn commit_local(
        &mut self,
        expected: Option<crate::Rank>,
        version: Version,
        may_leave: bool,
    ) -> Result<bool, Unavailable> {
        let current = self
            .rows
            .get(version.id())
            .and_then(Row::winner)
            .map(Version::rank);
        if current != expected {
            return Ok(false);
        }
        self.rows
            .entry(version.id().to_owned())
            .or_default()
            .local(version, may_leave);
        Ok(true)
    }

    fn state(&mut self) -> Result<State, Unavailable> {
        Ok(self.state.clone())
    }

    fn pending(&mut self, limit: usize) -> Result<Vec<Version>, Unavailable> {
        Ok(self
            .rows
            .values()
            .filter(|row| row.credit.is_none())
            .filter_map(|row| row.shared.clone())
            .take(limit)
            .collect())
    }

    fn carried(&mut self) -> Result<Vec<RememberedMessage>, Unavailable> {
        Ok(self.carried.values().cloned().collect())
    }

    fn private_count(&mut self) -> Result<usize, Unavailable> {
        Ok(self
            .rows
            .values()
            .filter(|row| row.private.is_some())
            .count())
    }

    fn row_ids(&mut self, after: Option<&str>, limit: usize) -> Result<Vec<String>, Unavailable> {
        use std::ops::Bound::{Excluded, Unbounded};
        Ok(self
            .rows
            .range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded))
            .take(limit)
            .map(|(id, _)| id.clone())
            .collect())
    }

    fn snapshot(&mut self) -> Result<Snapshot, Unavailable> {
        Ok(Snapshot {
            state: self.state.clone(),
            versions: self
                .rows
                .values()
                .filter_map(|row| row.shared.clone())
                .collect(),
            carried: self
                .carried
                .values()
                .filter(|entry| !entry.opened)
                .map(|entry| entry.message.clone())
                .collect(),
        })
    }

    fn apply(&mut self, update: Update) -> Result<(), Unavailable> {
        match update {
            Update::State(state) => self.state = state,
            Update::Read {
                position,
                digest,
                versions,
                carried,
                broken,
            } => {
                if carried.is_none() {
                    if let Some(known) = self.carried.get_mut(&digest) {
                        known.opened = true;
                    }
                    self.settle(digest);
                }
                self.merge(
                    Some(Credit::Message(position.number)),
                    versions,
                    carried.into_iter().collect(),
                );
                self.state.position = position;
                self.state.broken_message |= broken;
            }
            Update::Merge {
                source,
                versions,
                carried,
            } => self.merge(source, versions, carried),
            Update::Reconcile {
                ids,
                carried,
                file,
                at,
                new_line,
            } => {
                for id in ids {
                    if let Some(row) = self.rows.get_mut(&id) {
                        row.reconcile(&file, at, new_line);
                    }
                }
                for digest in carried {
                    if let Some(entry) = self
                        .carried
                        .get_mut(&digest)
                        .filter(|entry| !confirmed(&entry.source, &file, at, new_line))
                    {
                        entry.source = None;
                    }
                }
            }
            Update::ConfirmSettled(ids) => {
                for id in ids {
                    self.carried.remove(&id);
                    self.settle(id);
                }
            }
        }
        #[cfg(test)]
        if let Some(steps) = self.interrupt_after.as_mut() {
            *steps -= 1;
            if *steps == 0 {
                self.interrupt_after = None;
                return Err(Unavailable);
            }
        }
        Ok(())
    }
}

fn remember(settled: &mut Vec<String>, id: String) {
    if let Some(index) = settled.iter().position(|old| *old == id) {
        settled.remove(index);
    } else if settled.len() == 1_000 {
        settled.remove(0);
    }
    settled.push(id);
}
