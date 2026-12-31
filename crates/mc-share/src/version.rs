use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::Rank;

/// Build a new global row id from entropy supplied when the row is first
/// inserted, so copies of a store do not reuse an allocator's counter.
pub fn row_id(random: u128) -> String {
    format!("r.{random:032x}")
}

/// What a version says about the row. The columns and links are retained as
/// received; resolving a link or hiding a row in local tables is not an edit.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    /// Full replicated columns and links, including unresolved target ids.
    Body {
        /// The row adapter owns the field names. The core relays all of them.
        /// A writer names every field it knows, empty ones as null. A reader
        /// keeps what it has for a field that is left out, so computers that
        /// knew different earlier versions would show different rows.
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    /// A reviewed project removal. Its scope is not unioned with an older one.
    Removed {
        /// Only these computers hide their local copy when this removal wins.
        computers: Vec<String>,
        /// New members travel with the original removal when it is relayed.
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// Final and independent of local placement.
    Deleted {
        /// A reader carries new members without interpreting them.
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
}

impl Content {
    /// Whether this content is a final delete rather than a scoped removal.
    pub fn is_deleted(&self) -> bool {
        matches!(self, Self::Deleted { .. })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WireRank {
    #[serde(flatten)]
    value: Rank,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// Immutable material from one edit. Store adapters retain it separately
/// from the local projection, so they cannot reconstruct a different body
/// under the same rank when republishing it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    id: String,
    rank: WireRank,
    content: Content,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Version {
    /// Freeze freshly captured content. A live rank cannot represent a delete
    /// and a deleted rank cannot represent any other content.
    pub fn new(id: String, rank: Rank, content: Content) -> Option<Self> {
        (content.is_deleted() == (rank == Rank::DELETED)).then_some(Self {
            id,
            rank: WireRank {
                value: rank,
                extra: Map::new(),
            },
            content,
            extra: Map::new(),
        })
    }

    /// Freeze a final delete without inheriting any fields of the older row.
    pub fn deleted(id: String) -> Self {
        Self {
            id,
            rank: WireRank {
                value: Rank::DELETED,
                extra: Map::new(),
            },
            content: Content::Deleted { extra: Map::new() },
            extra: Map::new(),
        }
    }

    /// The stable id shared by all versions of this row.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The only ordering key for versions of the same row.
    pub fn rank(&self) -> Rank {
        self.rank.value
    }

    /// The full content to retain, not the contents of the local tables.
    pub fn content(&self) -> &Content {
        &self.content
    }

    /// Advance a locally edited body without discarding fields in the version
    /// envelope or rank that this build does not interpret.
    pub fn edit_body(&self, rank: Rank, fields: Map<String, Value>) -> Option<Self> {
        if rank <= self.rank() || rank == Rank::DELETED {
            return None;
        }
        let mut next = self.clone();
        next.rank.value = rank;
        next.content = Content::Body { fields };
        Some(next)
    }

    pub(crate) fn valid(&self) -> bool {
        self.content.is_deleted() == (self.rank() == Rank::DELETED)
    }
}

impl fmt::Debug for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Version")
            .field("id", &self.id)
            .field("rank", &self.rank())
            .finish_non_exhaustive()
    }
}
