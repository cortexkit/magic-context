//! The live build's session-row serde definition from commit 803f807b83, with comments omitted.
//! Keep the old fields and serde attributes so this tests the rollback reader,
//! not a permissive stand-in that might miss a change to an existing field.

use super::*;

/// The wrap-up target as that commit defines it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct WrapupTarget {
    pub until: u64,
    pub last_mid: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Durable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_reply: Option<MoveReplyReceipt>,
    #[serde(default, skip_serializing_if = "no_command_answers")]
    pub command_answers: Arc<Vec<CommandAnswer>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapup_target: Option<WrapupTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapup_retry: Option<crate::session::wrapup_retry::Retry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarizer_status: Option<crate::app_read::summarizer::Saved>,
    #[serde(default)]
    pub app: crate::app_read::SessionState,
    #[serde(default)]
    pub compaction: Option<(
        crate::preset::Features,
        cortexkit_role_compaction::notice::Conditions,
    )>,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub pending_keep: Option<BTreeSet<(String, String)>>,
    #[serde(default)]
    pub head_stale: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub marker_possible: bool,
    #[serde(default)]
    pub reminder_counter: u64,
    #[serde(
        default,
        skip_serializing_if = "crate::session::render_failed::State::is_empty"
    )]
    pub render_failed: crate::session::render_failed::State,
    pub version: u64,
    #[serde(default)]
    pub newest_applied: u64,
    #[serde(default)]
    pub reading_stale: bool,
    #[serde(default)]
    pub ignored_reading: Option<(u64, u64, u64)>,
    #[serde(default)]
    pub prompt_views_untrusted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_reading: Option<crate::session::SpentReading>,
    #[serde(default, skip_serializing_if = "crate::prompt_notes::Notes::is_empty")]
    pub notes: crate::prompt_notes::Notes,
    pub queued: BTreeSet<(String, String)>,
    pub reclaim_bookmark: u64,
    #[serde(default)]
    pub notice_reclaim_bookmark: u64,
    pub emergency_latched: bool,
    pub keep_requested: bool,
    pub baseline: Option<Arc<Baseline>>,
    #[serde(default)]
    pub nudges: crate::nudges::State,
    #[serde(default, skip_serializing_if = "crate::clock_note::State::is_empty")]
    pub clock_note: crate::clock_note::State,
    #[serde(default)]
    pub cut: Option<u64>,
    #[serde(default)]
    pub pruned_turns: u64,
    #[serde(default)]
    pub caveman: crate::lanes::CavemanState,
    #[serde(default)]
    pub drain: crate::summary::drain::Drain,
    #[serde(default)]
    pub no_progress: Option<(String, bool)>,
    #[serde(default)]
    pub floor_lifted_for: Option<String>,
    #[serde(default)]
    pub floor_pending_for: Option<(u64, String)>,
    #[serde(default)]
    pub unconfirmed: Vec<crate::session::Unconfirmed>,
    #[serde(default)]
    pub summary_unshown: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_floor: Option<crate::session::MoveFloor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_floor: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub numbers_unknown_tags: std::collections::BTreeSet<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_witness: Option<crate::session::stand_in::SummaryWitness>,
}
