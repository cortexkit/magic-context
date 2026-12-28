//! Resolved settings for scheduled maintenance.

use std::collections::{BTreeSet, HashMap};

impl Settings {
    /// Whether the dreamer runs for `project`.
    pub fn runs_for(&self, project: &str) -> bool {
        match &self.projects {
            Some(projects) => projects.contains(project),
            None => !self.excluded_projects.contains(project),
        }
    }

    /// The keeper's list can narrow the dreamer's project list, not widen it.
    pub fn keeper_runs_for(&self, project: &str) -> bool {
        self.runs_for(project)
            && self
                .keeper_projects
                .as_ref()
                .is_none_or(|projects| projects.iter().any(|id| id == project))
    }
}

/// What the engine reads from the person's settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Each task kind's schedule, `""` for one switched off. A kind not
    /// listed runs on its default schedule.
    pub schedules: HashMap<String, String>,
    /// The input and output token budget for a scheduled occurrence,
    /// including retries after account waits or a module restart.
    pub budget_tokens: u64,
    /// The projects the dreamer runs for, by id; `None` for every project
    /// with a session in this process except those in `excluded_projects`.
    /// The dreamer then acts as if only these projects had sessions: their
    /// own tasks, their one-time tasks, the person's own tasks carried by
    /// one of them, and the shared tasks of their workspaces.
    pub projects: Option<BTreeSet<String>>,
    /// Projects whose own setting switches maintenance off while `projects`
    /// is `None` (every project). Ignored when `projects` names the projects.
    pub excluded_projects: BTreeSet<String>,
    /// Restrict the keeper to these projects. `None` follows the dreamer;
    /// an empty list switches the keeper off.
    pub keeper_projects: Option<Vec<String>>,
    /// The confidence a row-changing keeper verdict needs to apply itself,
    /// 0 to 101. Below it the verdict becomes a proposal; 101 proposes
    /// every row-changing verdict.
    pub apply_min_confidence: u64,
    /// Each project's live branches besides its default branch, by project
    /// id: the other lines of the project that people run, such as a
    /// release line kept beside the main one. `verify` never rewrites or
    /// archives a memory it read on the main checkout while its project has
    /// another live branch, since the memory may describe that other line.
    pub branches: HashMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schedules: HashMap::new(),
            budget_tokens: DEFAULT_BUDGET_TOKENS,
            projects: None,
            excluded_projects: BTreeSet::new(),
            keeper_projects: None,
            apply_min_confidence: DEFAULT_KEEPER_APPLY_MIN_CONFIDENCE,
            branches: HashMap::new(),
        }
    }
}

/// The token budget for one task occurrence, counting every step's whole
/// prompt (cache reads included) and its output. A task that reads code runs
/// a tool loop whose prompt grows with each step, so it adds up quickly: in
/// the month before 0.50, the plugin's dreamer (Magic Context 0.49, which ran
/// the same tasks inside the host) recorded map and verify runs of 12M to 18M
/// at their largest. Tasks that read no code stayed under 2M, so the cap only
/// stops a runaway run. `dreamer.maxTokens` in the person's settings replaces
/// it.
pub const DEFAULT_BUDGET_TOKENS: u64 = 20_000_000;

/// The confidence a row-changing keeper verdict needs before it applies
/// itself (`dreamer.tasks.keeper.apply_min_confidence`), 0 to 101.
/// 101 proposes every row-changing verdict.
pub const DEFAULT_KEEPER_APPLY_MIN_CONFIDENCE: u64 = 90;
