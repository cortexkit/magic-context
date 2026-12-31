//! Durable state owned by one computer. Credit is evidence about the hub,
//! not a second version of the row; revoking it never discards the version.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    wire::{Carried, FileRef, Part, Position, TARGET_PART},
    Rank, Version,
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
    /// Local counter value at the last change of the shared version.
    pub changed_at: u64,
}

impl Row {
    /// Keep a version locally when the sealer could not publish it. Do not
    /// retract a different shared version or discard a newer private edit.
    pub fn hold_oversize(&mut self, rank: Rank) -> bool {
        if self.shared.as_ref().map(Version::rank) != Some(rank) {
            return false;
        }
        let held = self.shared.take();
        if self.private.as_ref().is_none_or(|v| v.rank() < rank) {
            self.private = held;
        }
        self.credit = None;
        true
    }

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
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The next part of that merge. Older stores can resume from part zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_progress: Option<FileMergeProgress>,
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
}

/// Local evidence for an interrupted full-set merge. It is not sent to peers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMergeProgress {
    pub(crate) mailbox_created: u64,
    pub(crate) head_number: u64,
    pub(crate) head_digest: String,
    pub(crate) next_part: u32,
    pub(crate) damaged: bool,
}

/// A clear head witness retained while waiting for an unavailable key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadSeen {
    /// Mailbox creation time in this observation.
    pub created: u64,
    /// The line advertised by this head.
    pub line: String,
    /// Id tested against the next head's ancestor list.
    pub file: String,
}

/// Store's durable identity for a rewind through a forked or newly made mailbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    /// High-water mark of the store's shared changes in this transaction.
    pub change: u64,
    /// Most recent settlement receipts at the same read cut.
    pub settled: Vec<String>,
}

/// A read transaction that keeps one stable replica snapshot while yielding
/// one owned part at a time. Dropping it releases the read transaction.
pub trait SnapshotReader {
    /// Read once before consuming the portions.
    fn metadata(&self) -> Snapshot;
    /// Read the next portion, approximately `wire::TARGET_PART` uncompressed.
    fn next_part(&mut self) -> Result<Option<Part>, Unavailable>;
}

/// Small index entry written with the message and its cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadEntry {
    /// Encoded message bytes as counted against the mailbox quota.
    pub bytes: usize,
    /// Key epoch from the envelope, if it was recognizable.
    pub key_epoch: Option<u64>,
}

/// Aggregate derived from only the locally read, contiguous mailbox prefix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailboxLog {
    /// Bytes read after the current checkpoint's coverage cut.
    pub suffix_bytes: usize,
    /// Oldest recognized key epoch after that cut.
    pub suffix_key: Option<u64>,
    /// Oldest message to keep, inclusive: the first known covered number
    /// whose byte sum, starting at `at` and going backwards, reaches `retain`.
    /// None means not enough bytes are known, so no covered messages are purged.
    pub retain_from: Option<u64>,
}

/// Amount of storage and age of envelopes still unread by this computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CarriedTotals {
    /// Number of opaque envelopes.
    pub count: usize,
    /// Total encoded bytes of these envelopes.
    pub bytes: usize,
    /// Earliest local receipt time, if any.
    pub oldest: Option<i64>,
}

/// A transaction marrying cursor progress or file credit to the data it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    /// The sealer exceeded the byte limit for one version. Keep the matching
    /// version local rather than blocking the rest of the pending queue.
    HoldOversize { id: String, rank: Rank },
    /// Update only replication metadata, without touching any rows.
    State(State),
    /// Save a new cursor and discard witnesses whose numbering is no longer trusted.
    Rewind(State),
    /// Forget log entries below the first message still in the stream.
    PruneLog(u64),
    /// Merge a single message and advance its cursor together.
    Read {
        /// Position after the message.
        position: Position,
        /// Local byte/key witness for this exact position.
        entry: ReadEntry,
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
    /// Credit only snapshot rows at or below the captured high-water mark.
    CreditSnapshot {
        /// Ids of versions written into the file, not of rows it left out.
        ids: Vec<String>,
        /// Snapshot high-water mark.
        change: u64,
        /// The installed file.
        file: String,
    },
    /// Credit carried envelopes included in the installed file by exact digest.
    CreditCarried {
        /// Digests actually sealed in one batch of the snapshot.
        digests: Vec<String>,
        /// The installed file.
        file: String,
    },
}

/// Store error; a failed write must leave either the old or the complete new
/// transaction visible on reopen, never a partial cursor/row update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unavailable;

/// Durable store operations. Applications can edit rows between steps, but
/// at most one replica engine drives a particular physical store at a time.
pub trait Store {
    /// Borrowed transaction used to pull a file's portions from one read cut.
    type ReadSnapshot<'a>: SnapshotReader
    where
        Self: 'a;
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

    /// Whether there is an uncredited shared version, without loading its body.
    fn has_pending(&mut self) -> Result<bool, Unavailable>;
    /// Select one opaque message that must be sent again.
    fn next_carried(&mut self) -> Result<Option<RememberedMessage>, Unavailable>;
    /// Whether this digest is already opened or settled locally.
    fn opened(&mut self, digest: &str) -> Result<bool, Unavailable>;
    /// Whether this file carries a locally opened message that it can shed.
    fn file_has_opened(&mut self, file: &str) -> Result<bool, Unavailable>;
    /// Read a bounded number of unopened messages in digest order.
    fn unopened(
        &mut self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, RememberedMessage)>, Unavailable>;
    /// Read only digests for reconciling carried credits.
    fn carried_ids(
        &mut self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>, Unavailable>;
    /// Small counters for health and the file-writing limit.
    fn carried_totals(&mut self) -> Result<CarriedTotals, Unavailable>;
    /// Aggregate the valid reader log; entries below the stream's first number
    /// or above our durable position do not contribute. For retention, sum
    /// known covered entries newest first and return the first number whose
    /// inclusive sum reaches `retain`. Ignore gaps; uncounted bytes can only
    /// increase the retained bytes.
    fn mailbox_log(
        &mut self,
        first: u64,
        at: u64,
        retain: usize,
    ) -> Result<MailboxLog, Unavailable>;

    /// Count locally retained private overlays for the health report.
    fn private_count(&mut self) -> Result<usize, Unavailable>;

    /// Read at most `limit` ids after the exclusive `after` id, in stable order.
    fn row_ids(&mut self, after: Option<&str>, limit: usize) -> Result<Vec<String>, Unavailable>;

    /// Read rows, carried messages, base file and position in one transaction.
    fn snapshot(&mut self) -> Result<Self::ReadSnapshot<'_>, Unavailable>;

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
    settled: Vec<String>,
    change: u64,
    read_log: BTreeMap<u64, ReadEntry>,
    #[cfg(test)]
    pub(crate) interrupt_after: Option<usize>,
    #[cfg(test)]
    pub(crate) interrupt_before_commit: bool,
}

impl MemoryStore {
    fn settle(&mut self, id: String) {
        remember(&mut self.settled, id);
    }

    fn merge(
        &mut self,
        source: Option<Credit>,
        versions: Vec<Version>,
        carried: Vec<RememberedMessage>,
    ) {
        for version in versions {
            let row = self.rows.entry(version.id().to_owned()).or_default();
            let old = row.shared.as_ref().map(Version::rank);
            row.merge(version, source.clone());
            if old != row.shared.as_ref().map(Version::rank) {
                self.change += 1;
                row.changed_at = self.change;
            }
        }
        for mut entry in carried {
            let digest = entry.message.digest();
            if let Some(old) = self.carried.get(&digest) {
                entry.opened |= old.opened;
                entry.message.since = entry.message.since.min(old.message.since);
                if entry.source.is_none() {
                    entry.source = old.source.clone();
                }
            }
            entry.opened |= self.settled.contains(&digest);
            if entry.opened {
                self.settle(digest.clone());
            }
            self.carried.insert(digest, entry);
        }
    }
}

impl Store for MemoryStore {
    type ReadSnapshot<'a> = MemorySnapshot<'a>;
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
        if may_leave {
            self.merge(None, vec![version], Vec::new());
        } else {
            self.rows
                .entry(version.id().to_owned())
                .or_default()
                .local(version, false);
        }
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

    fn has_pending(&mut self) -> Result<bool, Unavailable> {
        Ok(self
            .rows
            .values()
            .any(|row| row.credit.is_none() && row.shared.is_some()))
    }

    fn next_carried(&mut self) -> Result<Option<RememberedMessage>, Unavailable> {
        Ok(self
            .carried
            .values()
            .find(|message| !message.opened && message.source.is_none())
            .cloned())
    }

    fn opened(&mut self, digest: &str) -> Result<bool, Unavailable> {
        Ok(self.settled.iter().any(|old| old == digest)
            || self.carried.get(digest).is_some_and(|entry| entry.opened))
    }

    fn file_has_opened(&mut self, file: &str) -> Result<bool, Unavailable> {
        Ok(self.carried.values().any(|message| {
            message.opened
                && matches!(&message.source, Some(Credit::File(source)) if source == file)
        }))
    }

    fn unopened(
        &mut self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, RememberedMessage)>, Unavailable> {
        Ok(self
            .carried
            .range::<str, _>(after_id(after))
            .filter(|(_, entry)| !entry.opened)
            .take(limit)
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect())
    }

    fn carried_ids(
        &mut self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>, Unavailable> {
        Ok(self
            .carried
            .range::<str, _>(after_id(after))
            .take(limit)
            .map(|(id, _)| id.clone())
            .collect())
    }

    fn carried_totals(&mut self) -> Result<CarriedTotals, Unavailable> {
        let mut totals = CarriedTotals::default();
        for entry in self.carried.values().filter(|entry| !entry.opened) {
            totals.count += 1;
            totals.bytes += entry.message.bytes.len();
            totals.oldest = Some(
                totals
                    .oldest
                    .map_or(entry.message.since, |old| old.min(entry.message.since)),
            );
        }
        Ok(totals)
    }

    fn mailbox_log(
        &mut self,
        first: u64,
        at: u64,
        retain: usize,
    ) -> Result<MailboxLog, Unavailable> {
        let mut log = MailboxLog::default();
        for (_, entry) in self.read_log.range(first.max(at.saturating_add(1))..) {
            log.suffix_bytes += entry.bytes;
            log.suffix_key = log.suffix_key.into_iter().chain(entry.key_epoch).min();
        }
        if first <= at {
            let mut retained = 0;
            for (&number, entry) in self.read_log.range(first..=at).rev() {
                retained += entry.bytes;
                if retained >= retain {
                    log.retain_from = Some(number);
                    break;
                }
            }
        }
        Ok(log)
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

    fn snapshot(&mut self) -> Result<Self::ReadSnapshot<'_>, Unavailable> {
        Ok(MemorySnapshot {
            state: &self.state,
            change: self.change,
            settled: &self.settled,
            rows: self.rows.values().peekable(),
            carried: self.carried.values(),
        })
    }

    fn apply(&mut self, update: Update) -> Result<(), Unavailable> {
        #[cfg(test)]
        if self.interrupted(true) {
            return Err(Unavailable);
        }
        match update {
            Update::State(state) => self.state = state,
            Update::Rewind(state) => {
                self.read_log.clear();
                self.state = state;
            }
            Update::PruneLog(first) => self.read_log = self.read_log.split_off(&first),
            Update::Read {
                position,
                entry,
                digest,
                versions,
                carried,
                broken,
            } => {
                if carried.is_none() {
                    if let Some(known) = self.carried.get_mut(&digest) {
                        known.opened = true;
                        if !matches!(known.source, Some(Credit::File(_))) {
                            known.source = Some(Credit::Message(position.number));
                        }
                    }
                    self.settle(digest);
                }
                self.merge(
                    Some(Credit::Message(position.number)),
                    versions,
                    carried.into_iter().collect(),
                );
                self.read_log.insert(position.number, entry);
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
                }
            }
            Update::CreditSnapshot { ids, change, file } => {
                for id in ids {
                    if let Some(row) = self
                        .rows
                        .get_mut(&id)
                        .filter(|row| row.changed_at <= change && row.shared.is_some())
                    {
                        row.credit = Some(Credit::File(file.clone()));
                    }
                }
            }
            Update::HoldOversize { id, rank } => {
                if let Some(row) = self.rows.get_mut(&id) {
                    if row.hold_oversize(rank) {
                        self.change += 1;
                        row.changed_at = self.change;
                    }
                }
            }
            Update::CreditCarried { digests, file } => {
                for digest in digests {
                    if let Some(entry) = self.carried.get_mut(&digest) {
                        entry.source = Some(Credit::File(file.clone()));
                    }
                }
            }
        }
        #[cfg(test)]
        if self.interrupted(false) {
            return Err(Unavailable);
        }
        Ok(())
    }
}

fn after_id(after: Option<&str>) -> (std::ops::Bound<&str>, std::ops::Bound<&str>) {
    use std::ops::Bound::{Excluded, Unbounded};
    (after.map_or(Unbounded, Excluded), Unbounded)
}

/// Borrowed iterator over an in-memory read cut. Unlike a database adapter it
/// needs no transaction handle because the immutable borrow holds the cut.
pub struct MemorySnapshot<'a> {
    state: &'a State,
    change: u64,
    settled: &'a [String],
    rows: std::iter::Peekable<std::collections::btree_map::Values<'a, String, Row>>,
    carried: std::collections::btree_map::Values<'a, String, RememberedMessage>,
}

impl SnapshotReader for MemorySnapshot<'_> {
    fn metadata(&self) -> Snapshot {
        Snapshot {
            state: self.state.clone(),
            change: self.change,
            settled: self.settled.to_vec(),
        }
    }

    fn next_part(&mut self) -> Result<Option<Part>, Unavailable> {
        let mut part = Part::default();
        let mut len = 0;
        while let Some(row) = self.rows.peek() {
            if let Some(version) = &row.shared {
                let size = serde_json::to_vec(version).map_err(|_| Unavailable)?.len();
                if !part.versions.is_empty() && len + size > TARGET_PART {
                    break;
                }
                part.versions.push(version.clone());
                len += size;
            }
            self.rows.next();
        }
        if part.versions.is_empty() {
            let Some(entry) = self.carried.find(|entry| !entry.opened) else {
                return Ok(None);
            };
            part.carried.push(entry.message.clone());
        }
        Ok(Some(part))
    }
}

#[cfg(test)]
impl MemoryStore {
    fn interrupted(&mut self, before_commit: bool) -> bool {
        if self.interrupt_before_commit != before_commit {
            return false;
        }
        let Some(steps) = self.interrupt_after.as_mut() else {
            return false;
        };
        *steps -= 1;
        if *steps == 0 {
            self.interrupt_after = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn carried(&self) -> Result<Vec<RememberedMessage>, Unavailable> {
        Ok(self.carried.values().cloned().collect())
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
