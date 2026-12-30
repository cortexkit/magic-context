//! The key families in the shared context database metadata table.

pub mod move_in {
    pub const FENCE_PREFIX: &str = "mode3_move:";
    pub const REKEY_PROGRESS_PREFIX: &str = "mode3_rekey:";

    pub fn fence_key(harness: &str, session: &str) -> String {
        format!("{FENCE_PREFIX}{harness}:{session}")
    }
}

pub mod runner_move {
    pub const PROGRESS_PREFIX: &str = "mode3_runner_move:";
}

pub mod fork_copy {
    pub const PREFIX: &str = "ck_mc_fork_pending:";
}

pub mod move_renumber {
    pub const PROGRESS_PREFIX: &str = "mode3_renumber:";
}

pub mod harness_switch {
    pub const RECORD_PREFIX: &str = "mc_harness_switch:";
}

pub mod move_batches {
    pub const SEARCH_SKIP_PREFIX: &str = "message_index_skip:";
    pub const BATCH_PREFIX: &str = "mode3_batch:";
}

pub mod outgoing {
    pub const PREFIX: &str = "outgoing_hold:";
}

pub mod retire {
    pub const UNKNOWN_MEMBER_KEY: &str = "retire_list_unknown_member";
    pub const PLAN_EPOCH_KEY: &str = "retire_plan_epoch";
}

pub mod import {
    pub const DELETED_CHAT_PREFIX: &str = "import_deleted_chat:";
}

pub mod stored_text {
    pub const CURSOR: &str = "ck_mc_stored_text:";
}

pub mod went_back {
    pub const PREFIX: &str = "ck_mc_went_back:";

    pub fn key(harness: &str) -> String {
        format!("{PREFIX}{harness}")
    }
}

pub mod search_gaps {
    pub const PREFIX: &str = "ck_mc_search_gaps:";

    pub fn key(session: &str) -> String {
        format!("{PREFIX}{session}")
    }
}

pub mod spend_restrictions {
    pub const PREFIX: &str = "ck_mc_spend_restriction:";
}

pub mod child_scopes {
    pub const KEY_PREFIX: &str = "ck_mc_child_scopes:";
    pub const LINKS_PREFIX: &str = "ck_mc_child_scope_links:";
    pub const BINDINGS_PREFIX: &str = "ck_mc_child_scope_bindings:";
}

pub mod row_map_cleanup {
    pub const REVISION: &str = "message_fts_rowid_cleanup_revision";
}

pub mod project_leftovers {
    pub const APPROVAL_PREFIX: &str = "ck_mc_project_leftovers:";
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Class {
    MoveRecord,
    Session,
    IndexSkip,
    TagOwner,
    Compartment,
    Kept,
    TransientMove,
    OutgoingHold,
    Retire,
    Global,
}

use Class::*;

// Prefixes end in a colon; other entries are exact singleton keys. Shared
// store openers in unit-test builds reject unclassified writes. Ad hoc raw
// connections and CLI subprocesses are outside that guard. The standalone
// plugin and CLI keys are classed from their known writers, not guarded at
// runtime: a new family is left untouched and counted by `ck doctor`.
const FAMILIES: &[(&str, Class)] = &[
    // The 0.49 plugin and CLI read this as a stand-down marker. They refuse
    // the module's newer store schema, so the marker can go with the chat.
    (move_in::FENCE_PREFIX, MoveRecord),
    (runner_move::PROGRESS_PREFIX, MoveRecord),
    (move_renumber::PROGRESS_PREFIX, MoveRecord),
    (move_in::REKEY_PROGRESS_PREFIX, MoveRecord),
    // The harness switch's own record of a move it started, beside the
    // mover's fence for the same old chat name: the new chat's runner,
    // harness and session id and the list's checksum, no chat text. It goes
    // with that fence; one left alone by a crash before the mover's first
    // write has no fence to own it and stays (counted, never deleted).
    (harness_switch::RECORD_PREFIX, MoveRecord),
    ("agent_data_install:", Kept), // Receiver recovery receipt, not chat text.
    (move_batches::BATCH_PREFIX, TransientMove), // May contain staged chat text.
    (outgoing::PREFIX, OutgoingHold),
    ("retire_plan:", Retire),
    ("retire_scrub:", Retire),
    (retire::PLAN_EPOCH_KEY, Retire),
    (retire::UNKNOWN_MEMBER_KEY, Retire),
    // Ids of an erased chat, for the discard still to ask Engram for.
    (
        crate::context_migrations::moved_numbers_122::ERASED_DISCARD_PREFIX,
        Retire,
    ),
    // The id of a deleted chat, which no late import may bring back.
    (import::DELETED_CHAT_PREFIX, Retire),
    ("ck_mc_chunk_cursor:", Global),
    (stored_text::CURSOR, Global),
    (went_back::PREFIX, Global),
    (spend_restrictions::PREFIX, Global),
    (project_leftovers::APPROVAL_PREFIX, Global),
    (child_scopes::KEY_PREFIX, Global),
    (child_scopes::BINDINGS_PREFIX, Global),
    (child_scopes::LINKS_PREFIX, Global),
    (crate::context_migrations::cjk_117::CURSOR, Global),
    (
        crate::context_migrations::summary_search_123::CURSOR,
        Global,
    ),
    (
        crate::context_migrations::storage_names_121::CLEANUP_DONE,
        Global,
    ),
    (crate::context_migrations::storage_names_121::SCAN, Global),
    (crate::context_migrations::storage_names_121::RETRY, Global),
    (row_map_cleanup::REVISION, Global),
    (
        crate::context_migrations::storage_names_121::DEFERRED,
        Global,
    ),
    ("replica_hub_not_set_up", Global),
    ("replica_join_history_unreadable", Global),
    ("replica_routine_skips", Global),
    // The nightly task kinds of the last memory pack install ck-mc
    // acknowledged, for the settings it declares. No chat data.
    (crate::memory_profile::TASK_KINDS_RECORD_KEY, Global),
    (search_gaps::PREFIX, Session),
    (fork_copy::PREFIX, Session),
    // Standalone plugin keys (including families the Rust mover can update).
    (move_batches::SEARCH_SKIP_PREFIX, IndexSkip),
    ("retrospective_activity:", Session),
    ("pi_rich_text_rows_settled_at:", Session),
    ("tag_revision:", Session),
    ("tag_identity_revision:", Session),
    ("tag_revision_owner:", TagOwner),
    ("legacy_ck_tag_import:", Session),
    ("pi_identity_fold_guards:", Session),
    ("hidden_child:", Session),
    ("chunk_embed_windows:", Compartment),
    ("chunk_embed_backoff:", Compartment),
    ("retrospective_activity_backfill:", Global),
    ("memory_migration_5cat:", Global),
    ("tool_definition_measurements:windowed_since", Global),
    ("v22_legacy_compartment_boundary", Global),
    ("v22_legacy_memory_backfill", Global),
    ("v22_legacy_memory_backfill_cursor", Global),
    ("install_instance_id", Global),
    ("tag_revision_incarnation", Global),
    // Store-wide cache stamps from the plugin: random revisions, no chat data.
    ("chunk_scope_repair_revision", Global),
    ("chunk_scope_repair_binding_revision", Global),
    ("chunk_scope_repair_row_revision", Global),
    ("dreamer_tick_last_failure", Global),
    ("opencode2_hidden_children:", Global),
    ("opencode2_hidden_children_cleanup_complete", Global),
    ("v87_opencode2_relabel", Global),
];

pub fn names(class: Class) -> impl Iterator<Item = &'static str> {
    FAMILIES
        .iter()
        .filter_map(move |&(name, kind)| (class == kind).then_some(name))
}

pub fn class(key: &str) -> Option<Class> {
    FAMILIES.iter().find_map(|&(name, class)| {
        (key == name || (name.ends_with(':') && key.starts_with(name))).then_some(class)
    })
}

#[cfg(any(test, feature = "test-support"))]
#[path = "retire/metadata_test_guard.rs"]
pub mod test_guard;
