use serde::{Deserialize, Serialize};

const STAMP_BITS: u32 = 21;
const STAMP_MASK: u64 = (1 << STAMP_BITS) - 1;
const RANDOM_MASK: u64 = (1 << 63) - 1;
const FIRST_CLOCK_MS: i64 = 1_767_225_600_000; // 2026-01-01 00:00:00.000 UTC
const LAST_CLOCK_MS: i64 = 4_133_980_799_999; // 2100-12-31 23:59:59.999 UTC

/// A logical millisecond followed by 21 freshly drawn random bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Stamp(u64);

impl Stamp {
    /// Restore the packed representation stored alongside a version.
    pub fn from_packed(value: u64) -> Self {
        Self(value)
    }

    /// The persisted logical milliseconds and entropy bits together.
    pub fn packed(self) -> u64 {
        self.0
    }

    /// The logical time, which can run ahead of the physical clock after an edit.
    pub fn millis(self) -> u64 {
        self.0 >> STAMP_BITS
    }

    /// Advance the time component, then add fresh entropy. Clamping the packed
    /// number instead would give concurrent slow clocks the same successor.
    pub fn advance(self, clock_ms: i64, random: u64) -> Option<Self> {
        let clock_ms = clock_ms.clamp(FIRST_CLOCK_MS, LAST_CLOCK_MS) as u64;
        let millis = clock_ms.max(self.millis() + 1);
        if millis > (u64::MAX >> STAMP_BITS) {
            return None;
        }
        Some(Self((millis << STAMP_BITS) | (random & STAMP_MASK)))
    }
}

/// Nightly leases are ordered by the age of the mailbox before the lease
/// number, which can start over on a freshly created mailbox.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Lease {
    /// Mailbox creation time, or zero when there is no hub.
    pub created: u64,
    /// The lease number within that mailbox.
    pub number: u64,
}

/// The author or event whose priority a change should raise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// An edit by the person.
    Person,
    /// An explicit edit by an agent.
    Agent,
    /// A reviewed project removal.
    Removal,
    /// A change of owner or level.
    Move,
    /// A change of owner or level performed as part of a leased nightly run.
    NightlyMove {
        /// Identifies the move generation used when the run read the row.
        at_move: u64,
        /// Lease of the run making the move.
        lease: Lease,
    },
    /// A leased nightly change calculated for a specific move generation.
    Nightly {
        /// Identifies the move generation of the row used by the run.
        at_move: u64,
        /// The lease held by the run.
        lease: Lease,
    },
    /// A change that does not acquire special priority.
    Automatic,
    /// An irreversible delete, canonical regardless of the previous rank.
    Delete,
}

/// Independent caller-provided random draws for a rank update. Keeping them
/// outside the rule makes every change reproducible in a scheduled run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entropy {
    /// Low 21 bits for the actor-specific stamp, when the change sets one.
    pub actor: u64,
    /// Low 21 bits for the stamp of the latest change of any kind.
    pub last: u64,
    /// Low 63 bits for the final tie-breaker.
    pub tie: u64,
}

/// The priority of an immutable row version. Field order is merge order;
/// receipt time, sequence numbers and writer identity are not tie-breakers.
/// SQLite has no unsigned integer column: retain a rank as a sortable blob
/// (see [`Rank::to_sortable`]) or text that preserves unsigned lexical order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Rank {
    /// The last person's edit.
    pub person: Stamp,
    /// The last agent's edit.
    pub agent: Stamp,
    /// The last reviewed removal.
    pub removal: Stamp,
    /// The count of moves to another owner or level.
    pub moves: u64,
    /// The mailbox creation time of the last nightly lease to change the row.
    pub lease_created: u64,
    /// The number of the last nightly lease to change the row.
    pub lease_number: u64,
    /// The last change, including changes without special priority.
    pub last: Stamp,
    /// Independent random tie-breaker for otherwise identical ranks.
    pub tie: u64,
}

impl Rank {
    /// Encode every component as an unsigned big-endian word so a bytewise
    /// database comparison (including `DELETED`) agrees with [`Ord`].
    pub fn to_sortable(self) -> [u8; 64] {
        let mut bytes = [0; 64];
        for (out, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip([
            self.person.0,
            self.agent.0,
            self.removal.0,
            self.moves,
            self.lease_created,
            self.lease_number,
            self.last.0,
            self.tie,
        ]) {
            out.copy_from_slice(&word.to_be_bytes());
        }
        bytes
    }

    /// Decode the fixed-width blob produced by [`Rank::to_sortable`].
    pub fn from_sortable(bytes: [u8; 64]) -> Self {
        let word = |index: usize| u64::from_be_bytes(bytes.as_chunks::<8>().0[index]);
        Self {
            person: Stamp(word(0)),
            agent: Stamp(word(1)),
            removal: Stamp(word(2)),
            moves: word(3),
            lease_created: word(4),
            lease_number: word(5),
            last: Stamp(word(6)),
            tie: word(7),
        }
    }

    /// The one rank for all deletes, above every ordinary change.
    pub const DELETED: Self = Self {
        person: Stamp(u64::MAX),
        agent: Stamp(u64::MAX),
        removal: Stamp(u64::MAX),
        moves: u64::MAX,
        lease_created: u64::MAX,
        lease_number: u64::MAX,
        last: Stamp(u64::MAX),
        tie: u64::MAX,
    };

    /// A run cannot borrow the newer lease already recorded at the same move
    /// generation. This check is made before stamping its change.
    pub fn lease_too_old(self, at_move: u64, lease: Lease) -> bool {
        self.moves == at_move
            && (lease.created, lease.number) < (self.lease_created, self.lease_number)
    }

    /// Raise the event's fields while preserving the priority it built on.
    /// None means no change may be made: a delete is final, an older lease is
    /// fenced out, or the input rank has exhausted a numeric field.
    pub fn advance(mut self, change: Change, clock_ms: i64, entropy: Entropy) -> Option<Self> {
        if change == Change::Delete {
            return Some(Self::DELETED);
        }
        // The maximal last stamp cannot advance, including for a delete.
        let last = self.last.advance(clock_ms, entropy.last)?;
        match change {
            Change::Person => self.person = self.person.advance(clock_ms, entropy.actor)?,
            Change::Agent => self.agent = self.agent.advance(clock_ms, entropy.actor)?,
            Change::Removal => self.removal = self.removal.advance(clock_ms, entropy.actor)?,
            Change::Move => {
                self.moves = self.moves.checked_add(1)?;
                (self.lease_created, self.lease_number) = (0, 0);
            }
            Change::NightlyMove { at_move, lease } => {
                if self.moves != at_move || self.lease_too_old(at_move, lease) {
                    return None;
                }
                self.moves = self.moves.checked_add(1)?;
                (self.lease_created, self.lease_number) = (lease.created, lease.number);
            }
            Change::Nightly { at_move, lease } => {
                if self.moves != at_move || self.lease_too_old(at_move, lease) {
                    return None;
                }
                (self.lease_created, self.lease_number) =
                    (self.lease_created, self.lease_number).max((lease.created, lease.number));
            }
            Change::Automatic | Change::Delete => {}
        }
        self.last = last;
        self.tie = entropy.tie & RANDOM_MASK;
        Some(self)
    }
}
