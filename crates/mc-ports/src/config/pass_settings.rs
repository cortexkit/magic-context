//! Resolved settings for a transform pass.

use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct Settings {
    /// Usage, as a percentage of the usable window, at which a pass executes.
    pub execute_threshold_percentage: f64,
    /// Which setting decided the threshold, as the apps' session metadata
    /// names it (`default` when nothing is configured).
    pub execute_threshold_source: &'static str,
    /// Reasoning tokens the newest assistant messages keep; older reasoning
    /// is dropped on every pass that rebuilds.
    pub keep_reasoning_tokens: u64,
    /// The newest results of these tools are never dropped automatically:
    /// tool name to how many results it keeps.
    pub protected_tools: BTreeMap<String, u64>,
    /// Tokens of the newest tool output the routine heuristics leave alone;
    /// derived from the usable window when not set.
    pub protected_tokens: Option<u64>,
    /// For sessions with `ctx_keep`: if the first clean-up after reaching the
    /// execute threshold frees less than this share of the usable window,
    /// ask the model to call `ctx_keep`. At 100, ask regardless of savings.
    pub keep_min_recovery_percentage: f64,
    /// What `ctx_keep` may keep, as a share of the usable window. Tags past
    /// it, in the order the model listed them, are not kept.
    pub keep_max_percentage: f64,
    /// The history head's budget, as a share of the window up to the execute
    /// threshold.
    pub history_budget_percentage: f64,
    /// Project memories shown in the head, in tokens.
    pub memory_budget_tokens: u64,
    /// User profile lines shown in the head, in tokens.
    pub profile_budget_tokens: u64,
    /// `memory.enabled`: project memories, primers and their search.
    pub memory_enabled: bool,
    /// `project_docs.enabled`: include the project's documents in the head.
    pub project_docs_enabled: bool,
    /// `memory.git_commit_indexing.enabled`: commit search. Off by default.
    pub git_commits_enabled: bool,
    /// `memory.git_commit_indexing.since_days`: how far back a project's
    /// commits are indexed (7 to 3650, default 365).
    pub git_since_days: u64,
    /// `memory.git_commit_indexing.max_commits`: commits kept per project,
    /// oldest evicted first (100 to 20000, default 2000).
    pub git_max_commits: u64,
    /// `memory.auto_promote`: facts a summary finds become project memories.
    pub auto_promote: bool,
    /// The nightly review of what is known about the person can run: the
    /// dreamer is on and `dreamer.tasks.review-user-memories` has a schedule.
    /// Only then is a summary asked for observations about the person, and
    /// only then are they stored: without the review nobody would read them.
    pub observes_person: bool,
    /// The embedding provider `ctx_search` scores by meaning with; `None`
    /// leaves search to word-based matching.
    pub embedding: Option<crate::embedding::Provider>,
    /// A remote embedding provider was requested but could not be configured.
    pub invalid_remote_embedding: bool,
    /// `rerank.*`: who scores an explicit prose search's best candidates.
    pub rerank: super::rerank::Reranker,
    /// `clock_note`: the least time between two clock notes, in
    /// milliseconds ([`crate::clock_note`]). `None` when it is `false`.
    pub clock_note: Option<u64>,
    /// `mural.enabled`: the history head carries an image of the project
    /// memories its memory budget left out, on models that read images.
    pub mural_enabled: bool,
    /// `memory.auto_search`: memory hints on a person's message.
    pub auto_search: AutoSearch,
    /// `caveman_text_compression`: older long text compressed by age, for
    /// sessions with a summarizer. `None` when off, the default.
    pub caveman: Option<Caveman>,
    /// The user-level `language`, lower-cased: the summarizer writes its
    /// prose in it. `None` writes English.
    pub language: Option<String>,
    /// `commit_cluster_trigger`: the summarizer runs, at any usage, once the
    /// history it could read holds this many separate stretches of work that
    /// ended in commits. `None` when turned off.
    pub commit_clusters: Option<u64>,
    /// The user-level `keep_subagents`: a summary's child sessions are kept
    /// for inspection on a runner that keeps sessions by policy, rather than
    /// deleted once their hold ends. Off by default.
    pub keep_subagents: bool,
}

/// How the caveman lane compresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caveman {
    /// Text shorter than this, in bytes of its own text, stays as it is.
    pub min_chars: u64,
    /// The English word lists apply; for another `language`, only the
    /// language-neutral passes run.
    pub english_word_rules: bool,
}

/// When a person's message gets a memory hint.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoSearch {
    pub enabled: bool,
    /// The relevance a fragment needs to appear in the hint.
    pub score_threshold: f64,
    /// Shorter prompts get no hint: too little to search with.
    pub min_prompt_chars: usize,
}

impl Default for AutoSearch {
    fn default() -> Self {
        Self {
            enabled: true,
            score_threshold: 0.6,
            min_prompt_chars: 20,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            execute_threshold_percentage: 65.0,
            execute_threshold_source: "default",
            keep_reasoning_tokens: 10_000,
            protected_tools: BTreeMap::from([("todowrite".into(), 1), ("ctx_reduce".into(), 3)]),
            protected_tokens: None,
            keep_min_recovery_percentage: 30.0,
            keep_max_percentage: 30.0,
            history_budget_percentage: 0.15,
            memory_budget_tokens: 4_000,
            profile_budget_tokens: 4_000,
            memory_enabled: true,
            project_docs_enabled: true,
            git_commits_enabled: false,
            git_since_days: 365,
            git_max_commits: 2000,
            auto_promote: true,
            observes_person: true,
            embedding: None,
            invalid_remote_embedding: false,
            rerank: super::rerank::Reranker::local_synapse(),
            clock_note: Some(crate::clock_note::DEFAULT_INTERVAL_MS),
            mural_enabled: false,
            auto_search: AutoSearch::default(),
            caveman: None,
            language: None,
            commit_clusters: Some(3),
            keep_subagents: false,
        }
    }
}

/// The protected tail's default size for a usable window: 5% of it, at
/// least 8% capped at 16,000 tokens, and never more than 64,000.
pub fn default_protected_tokens(usable_window: u64) -> u64 {
    let usable = usable_window as f64;
    let lower = (0.08 * usable).round().min(16_000.0);
    let target = (0.05 * usable).round();
    target.max(lower).min(64_000.0) as u64
}
