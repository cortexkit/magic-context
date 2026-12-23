//! The move list of a harness switch that leaves closed history in place.
//!
//! The runners keep the closed part of a chat, everything up to the border,
//! under its old message numbers and ids. Only the messages after the border
//! are written into the new harness, so only they are in this list. Rows
//! Magic Context stored up to the border keep their numbers and ids. In the
//! large message tables they also keep the name they are stored under
//! ([`crate::storage_name`]); in every other table only the chat's name
//! changes.
//!
//! The messages in the list stay visible to the model after the switch, with
//! the reductions that were already applied to them. So the list also carries
//! the source's applied view, and for each source part the parts it became.
//!
//! A chat can switch before anything of it is closed. It then has no border,
//! the list holds every message, and every rule about rows "after the border"
//! covers the whole chat.

use std::collections::BTreeSet;

use cortexkit_role_compaction::view::View;
pub use cortexkit_role_compaction::{
    move_list::{MoveRow, SourceAttachment, SourceEntry, SourcePart},
    SealedThrough,
};

/// What a version 2 list says beyond a plain move request.
#[derive(Clone, Debug)]
pub struct Closed {
    /// The last closed message, or none when nothing of the chat is closed yet.
    pub border: Option<SealedThrough>,
    /// The view the source applied last, as it was at the freeze.
    pub view: View,
    pub kept: Vec<MoveRow>,
}

impl Closed {
    /// The number of the last closed message; 0 when nothing is closed yet.
    pub fn through(&self) -> u64 {
        self.border.as_ref().map_or(0, |border| border.ordinal)
    }

    /// The last closed message as a place for a cut.
    pub fn border_cut(&self) -> Option<(u64, &str)> {
        self.border
            .as_ref()
            .map(|border| (border.ordinal, border.mid.as_str()))
    }
}

/// The source messages a destination row took something from, in source
/// order. None for a row the destination added.
pub fn sources(row: &MoveRow) -> &[SourceEntry] {
    row.source.as_deref().unwrap_or_default()
}

/// The source view's edits on the destination's parts, ready to follow the
/// new head and cut in the first view.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CarriedEdits {
    pub ops: Vec<cortexkit_role_compaction::view::EditOp>,
    /// Edits whose content cannot be expressed in the destination, so the
    /// original part is visible again.
    pub restored: u64,
    /// Drops the model had asked for that no view carried yet.
    pub queued_applied: u64,
    /// The new parts whose asked-for drop can't land yet, as (message id,
    /// part id). They wait in the new chat.
    pub waiting: QueuedDrops,
}

/// Parts the model asked to drop, as (source message id, source part id).
pub type QueuedDrops = BTreeSet<(String, String)>;
