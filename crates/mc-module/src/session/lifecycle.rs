//! Creating, restoring and freeing a session, and Setup.

use super::*;
use cortexkit_role_compaction::read::Role;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;

impl Session {
    pub(super) fn counter(&self) -> crate::count::Counter {
        crate::count::Counter::for_model(Some(&format!(
            "{}/{}",
            self.conditions.model.provider, self.conditions.model.model
        )))
    }

    /// [`Session::app_publish_update`] for a test that drives a session
    /// without a worker, whose save at the end of a job writes the decisions.
    #[cfg(test)]
    pub(crate) fn publish_app(&mut self, app: &crate::app_read::AppRead, checkpoint: bool) {
        self.app_publish_update(app, checkpoint);
        self.app_save_decisions();
    }
    pub fn new(
        route: &Route,
        request: &SetupRequest,
        features: Features,
        db: Option<Arc<ContextDb>>,
    ) -> Self {
        Self {
            live_move_gate: None,
            personal_background: None,
            build_move_hold: None,
            command_answers: Default::default(),
            wrapup_target: None,
            wrapup_history: None,
            host_compaction: None,
            prepared_view: None,
            management: crate::management::Management::Managed,
            wrapup_retry: None,
            wrapup_timer_ready: false,
            wrapup_ask_spend_limit: false,
            summarizer_status: None,
            wrapup_attempt: false,
            app: Default::default(),
            app_projection: Default::default(),
            app_decisions: Vec::new(),
            app_decisions_revision: 0,
            app_decisions_unsaved: Default::default(),
            app_cause: "publication".into(),
            db,
            project: route.project.clone(),
            workdir: folder_of(route),
            agent_id: route.agent_id.clone().filter(|_| !route.personal()),
            setup_scope: None,
            chat_scope: None,
            chat_unscoped: None,
            scope_was_saved: false,
            key: route.session.clone(),
            features,
            preset: crate::catalog::Preset::parse(&request.preset)
                .unwrap_or(crate::catalog::Preset::Head),
            // A Fonso's next chat must not start again at the old chat's IDs.
            reminder_counter: crate::wall_clock::now_ms(),
            reminder_records: Default::default(),
            reminder_status_log: Default::default(),
            undeliverable_reminders: Default::default(),
            render_failed: Default::default(),
            conditions: conditions_of(request),
            limits: crate::reads::Limits::from_setup(request.limits.as_ref()),
            read_wait: Default::default(),
            window_over_budget: false,
            warned_no_prompt: false,
            logged_memory_budget_bound: false,
            notes: Default::default(),
            surface_tokens: (None, None),
            threshold: (
                crate::pass::Settings::default().execute_threshold_percentage,
                "default",
            ),
            index: Index::default(),
            view_validation: Default::default(),
            search_dirty_from: None,
            search_reconcile_from: None,
            named_search_changes: Vec::new(),
            scan_counts: crate::summary::chunk::CountCache::default(),
            due_window: crate::summary::due::Window::default(),
            #[cfg(any(test, feature = "notice-cost-timing"))]
            legacy_summary_scan: false,
            index_ready: true,
            retry_named_notice: false,
            transcript_behind: None,
            witness: None,
            owed: Default::default(),
            refused_reads: Default::default(),
            suspended: false,
            suspended_reason: None,
            child_harness: request.child_harness.clone(),
            view_anchor: request.view_anchor == Some(true),
            latest: None,
            first_view_tries: 0,
            setup_view_seen: None,
            empty_head: None,
            version: 0,
            newest_applied: 0,
            reading_stale: false,
            ignored_reading: None,
            prompt_views_untrusted: false,
            late_readings: Vec::new(),
            spent_reading: None,
            queued: BTreeSet::new(),
            reclaim_bookmark: 0,
            notice_keep: false,
            swept_this_stay: false,
            next_pressure_pass: None,
            keep_due: None,
            kept_parts: BTreeSet::new(),
            emergency_latched: false,
            next_latch: false,
            next_rearm: false,
            summary_unshown: false,
            latest_unknown: false,
            adoption_retry: None,
            summaries_missing: None,
            next_keep: None,
            failed_parts: BTreeSet::new(),
            keep_requested: false,
            pending_keep: None,
            pending_keep_after: None,
            handled_keep_call: None,
            seq: 0,
            summaries: Summaries::default(),
            summaries_unread: false,
            damaged_summaries_from: None,
            reverted_summaries: None,
            revert_delete_failed: false,
            head_summaries: None,
            baseline: None,
            next_baseline: None,
            next_flush: false,
            caveman: lanes::CavemanState::default(),
            next_caveman: None,
            next_covered: Vec::new(),
            refused_once: BTreeSet::new(),
            transcript_retry: None,
            open_refusal: None,
            refusal_unjudged: false,
            refusal_summary_due: false,
            summarizing: false,
            following_restart: None,
            saved_turn_two_asked: false,
            stretch_check_pending: false,
            pending_publication: None,
            summary_input_deleted: false,
            account_wait: None,
            routing_not_ready_streak: 0,
            app_rounds_without_result: 0,
            run_start: None,
            last_served_ms: 0,
            fold_due: false,
            head_stale: false,
            marker_possible: false,
            lost_view_due: false,
            lost_view_offers: 0,
            lost_view_offer: None,
            nudges: crate::nudges::State::default(),
            reduce_reminder_plan: Default::default(),
            clock_note: crate::clock_note::State::default(),
            cut: None,
            pruned_turns: 0,
            tools_only: false,
            no_progress: None,
            floor_lifted_for: None,
            floor_pending_for: None,
            floor_lift_short: false,
            drain: Default::default(),
            reservation: None,
            image_outputs: std::collections::BTreeMap::new(),
            media_texts: Default::default(),
            memory_context: None,
            memory_context_agent: None,
            fleet_placement: Default::default(),
            last_memory_context_read: None,
            memory_context_saved_only: false,
            app_memory_packs: None,
            setup_pack_state: None,
            workspace_write_pending: false,
            project_context_write_pending: false,
            last_project_read: 0,
            authority: None,
            live_pack_authority: Default::default(),
            memory_categories: None,
            head_classes: None,
            unconfirmed: Vec::new(),
            store: None,
            mural_image: None,
            move_floor: None,
            move_floor_unplaced_logged: BTreeSet::new(),
            move_floor_held: false,
            numbers_refused: None,
            numbers_floor_held: false,
            numbers_covered: None,
            numbers_views_held: false,
            numbers_running_logged: None,
            numbers_unknown_tags: BTreeSet::new(),
            reoffer_pending: false,
            signed_floor: None,
            disproved_floor: None,
            statement_seq: None,
            statement_epoch: None,
            statement_late: false,
            late_statements: 0,
            runner_reads: RunnerReads::default(),
            agent_recorded: false,
        }
    }

    pub(crate) fn use_live_move_gate(&mut self, gate: Arc<crate::agent_data::gate::Gate>) {
        self.live_move_gate = Some(gate);
    }

    pub(crate) fn take_build_move_hold(&mut self) -> Option<crate::agent_data::Gated> {
        self.build_move_hold.take()
    }

    /// Save the session's state here before each view it hands over.
    pub fn set_store(&mut self, store: Option<Arc<crate::store::Store>>) {
        if let Some(store) = &store {
            self.app_decisions = store.app_decisions(&self.key);
            self.app_decisions_revision += 1;
        }
        self.store = store;
    }

    /// Count this session in the module's health while its runner reads are
    /// refused.
    pub(crate) fn share_refused_reads(&mut self, reads: &crate::health::RefusedReads) {
        self.refused_reads = reads.register();
    }

    /// Whether the session's memory context is known yet.
    pub fn has_memory_context(&self) -> bool {
        self.memory_context.is_some()
    }

    /// Whether this process still has to read the chat's memory context.
    pub(crate) fn memory_context_unread(&mut self) -> bool {
        std::mem::take(&mut self.memory_context_saved_only) || self.memory_context.is_none()
    }

    /// The context came from this module's store alone. The next call that
    /// needs a current one still reads it.
    pub(crate) fn memory_context_not_read_yet(&mut self) {
        self.memory_context_saved_only = true;
    }

    pub(crate) fn memory_context_needs_resolve(&self) -> bool {
        self.memory_context
            .as_ref()
            .is_none_or(crate::memory_profile::MemoryContext::needs_resolve)
    }

    pub(crate) fn begin_memory_context_read(&mut self, at_setup: bool) -> bool {
        let now = tokio::time::Instant::now();
        if !at_setup
            && self
                .last_memory_context_read
                .is_some_and(|last| now.duration_since(last) < std::time::Duration::from_secs(60))
        {
            return false;
        }
        self.last_memory_context_read = Some(now);
        true
    }

    pub(crate) fn current_memory_context(&self) -> Option<&crate::memory_profile::MemoryContext> {
        self.memory_context.as_ref()
    }

    pub(crate) fn memory_context_agent(&self) -> Option<&str> {
        self.memory_context_agent.as_deref()
    }

    pub(crate) fn note_memory_context_agent(&mut self, agent: Option<&str>) {
        self.memory_context_agent = agent.map(str::to_owned);
    }

    pub(crate) fn forget_memory_context(&mut self) {
        self.memory_context = None;
        self.memory_categories = None;
        self.memory_context_agent = None;
        self.authority = None;
        self.head_classes = None;
        self.app_memory_packs = None;
        self.last_memory_context_read = None;
    }

    pub(crate) fn inherit_memory_context(&mut self, old: &Self) {
        if let Some(context) = old.current_memory_context() {
            self.note_memory_context_agent(old.memory_context_agent());
            self.set_memory_context(context.clone());
        }
    }

    pub(crate) fn app_pack_projection(&self) -> Option<&Value> {
        self.app_memory_packs.as_ref()
    }

    pub(crate) fn memory_folder(&self) -> Option<&str> {
        crate::route::memory_folder(self.project.as_ref(), self.workdir.as_deref())
    }

    /// Whether the session's memory context was resolved from Entorhinal
    /// refusing its agent as gone (retired or merged).
    pub(crate) fn agent_reported_gone(&self) -> bool {
        self.memory_context
            .as_ref()
            .is_some_and(|context| context.agent_gone)
    }

    /// The session's preset.
    pub(crate) fn preset(&self) -> crate::catalog::Preset {
        self.preset
    }

    /// `true` the first time it is asked for this loaded session, and
    /// `false` after: the session's agent is recorded once per load.
    pub(crate) fn take_agent_record(&mut self) -> bool {
        !std::mem::replace(&mut self.agent_recorded, true)
    }

    /// Switch the session to the workspace Entorhinal now places its project
    /// in. `project` is the project that answer named: an answer that names
    /// another one, or none, says the chat's folder no longer belongs to the
    /// project whose membership gave the chat its workspace, so the workspace
    /// ends. The pack and the project stay as they are until the next Setup.
    ///
    /// A head runs for months, so a move of its project to another workspace
    /// has to reach it. No fold is forced: the old workspace's memories leave
    /// the head and the new one's arrive as memory-update lines in `m[1]`,
    /// like any memory change, and the next fold chooses again. The profile
    /// pin stays as it was fixed. Returns whether the workspace changed.
    pub fn follow_workspace(&mut self, project: Option<&str>, workspace: Option<String>) -> bool {
        if self.workspace_head().is_some() {
            return false;
        }
        let Some(context) = self.memory_context.as_mut() else {
            return false;
        };
        let same_project = context.project_id.as_deref() == project;
        if !same_project {
            // A pack load that began before this answer still carries the
            // workspace; it must not bring it back.
            self.last_project_read += 1;
        }
        let workspace = workspace.filter(|_| same_project);
        let changed = context.workspace_id != workspace;
        if changed {
            tracing::info!(
                session = %self.key.session,
                project = %project.unwrap_or("(none)"),
                workspace = %workspace.as_deref().unwrap_or("(none)"),
                previous_workspace = %context.workspace_id.as_deref().unwrap_or("(none)"),
                "ck-mc: session: the project's workspace changed; the head shows the change at its next memory update"
            );
            context.workspace_id = workspace;
            self.authority = crate::memory_levels::Authority::from_context(context);
            self.live_pack_authority
                .update(context, self.authority.as_ref());
            self.workspace_write_pending = true;
        }
        // Memory authority takes effect now even if SQLite is busy. An
        // identical answer must retry saving without reporting a move again.
        if let Some(store) = self.store.as_ref().filter(|_| self.workspace_write_pending) {
            self.workspace_write_pending =
                !store.set_memory_workspace(&self.key, context.workspace_id.as_deref());
        }
        changed
    }

    /// Restore the stored outcome, without writing it again.
    pub fn set_memory_context(&mut self, context: crate::memory_profile::MemoryContext) {
        self.authority = crate::memory_levels::Authority::from_context(&context);
        self.live_pack_authority
            .update(&context, self.authority.as_ref());
        self.memory_categories = Some(match &self.authority {
            Some(authority) => authority.categories.clone(),
            None => crate::memory_categories::Categories::of_context(&context),
        });
        self.app_memory_packs = Some(crate::app_read::memory_packs(Some(&context)));
        self.memory_context = Some(context);
        self.head_classes = None;
    }

    pub(crate) fn live_pack_authority(&self) -> crate::summary::two_pass::pack_authority::Live {
        self.live_pack_authority.clone()
    }

    /// Change the data the next tool call or summary run sees. The head's
    /// categories change too, but the runner keeps its current request edits
    /// until a normal rebuild is due. When `stamped_project` is the project
    /// the answer names (the route was stamped with it), this also releases,
    /// in the store, held second-turn stages of any chat in that project
    /// whose pack or reader no longer match, sending their facts back to the
    /// backlog with one attempt spent.
    pub(crate) fn apply_project_context(
        &mut self,
        read: u64,
        context: crate::memory_profile::MemoryContext,
        stamped_project: Option<&str>,
    ) -> bool {
        self.note_project_read(read);
        // Only a read made for a route stamped with this project may release
        // its held stages; an unstamped route's read names the project but
        // not its pack.
        if let Some((db, project)) = self
            .db
            .as_ref()
            .zip(stamped_project)
            .filter(|(_, project)| {
                !context.loading && context.project_id.as_deref() == Some(*project)
            })
        {
            if let Err(error) = crate::summary::two_pass::turn_two::release_on_project_pack(
                db, project, read, &context,
            ) {
                tracing::warn!(%project, %error, "ck-mc: turn two: could not release held stages for a project pack update; leaving them for the owning chats or the next module start");
            }
        }
        let same_outcome = self
            .memory_context
            .as_ref()
            .is_some_and(|old| old.same_outcome(&context));
        let new_view = !same_outcome
            || self
                .memory_context
                .as_ref()
                .is_some_and(|old| old.loading != context.loading || old.loaded != context.loaded);
        if !same_outcome || self.project_context_write_pending {
            self.project_context_write_pending = self.store.as_ref().is_some_and(|store| {
                self.live_move_gate
                    .as_ref()
                    .is_some_and(|gate| !gate.save_allowed(&self.key))
                    || !store.write_project_context(&self.key, &context)
            });
            self.workspace_write_pending = false;
        }
        if new_view {
            self.set_memory_context(context);
        }
        new_view
    }

    pub(crate) fn note_project_read(&mut self, read: u64) {
        self.last_project_read = read;
    }

    /// The folder read can finish after a later Setup or tool retry. Apply
    /// only an answer still meant for this session and its stamped project.
    pub(crate) fn follow_project_pack(
        &mut self,
        read: u64,
        outcome: &crate::memory_profile::MemoryContext,
    ) -> bool {
        if read < self.last_project_read
            || self.config_project_id().is_none()
            || self.config_project_id() != outcome.project_id.as_deref()
        {
            return false;
        }
        let Some(old) = &self.memory_context else {
            return false;
        };
        let mut next = outcome.clone();
        next.agent_gone = old.agent_gone;
        next.session_read_incomplete = old.session_read_incomplete;
        next.catalog_generations = old.catalog_generations.clone();
        next.ignored_project_pins = old.ignored_project_pins.clone();
        self.apply_project_context(read, next, outcome.project_id.as_deref())
    }

    /// Whether the summarizer may read and admit memories: configured, and
    /// the session's categories let it write memories (its memory profile
    /// was not refused, and its chosen pack can be written with here). A
    /// refused profile keeps existing memories in the head.
    pub(super) fn memory_admissions(&self, settings: &Settings) -> bool {
        settings.memory_enabled
            && !self
                .memory_categories
                .as_ref()
                .is_some_and(|categories| categories.refused().is_some())
    }

    /// The key for staging facts. A session without either memory owner
    /// summarizes its history without extracting facts.
    pub(super) fn writable_memory_level(&self) -> Option<String> {
        self.memory_project().map(str::to_owned).or_else(|| {
            self.workspace_head()
                .map(|head| crate::memory_levels::agent_staging_key(&head.agent))
        })
    }

    pub(super) fn memory_project(&self) -> Option<&str> {
        self.project
            .as_ref()
            .map(|project| project.id.as_str())
            .filter(|id| !crate::memory_levels::is_reserved_project_key(id))
    }

    pub(crate) fn workspace_head(&self) -> Option<&crate::memory_context::WorkspaceHead> {
        let head = self.memory_context.as_ref()?.workspace_head.as_ref()?;
        (!self.personal()
            && self.features.summarizer
            && self.project.is_none()
            && self.agent_id.as_deref() == Some(head.agent.as_str()))
        .then_some(head)
    }

    pub(super) fn memory_workspace(&self) -> Option<&str> {
        if self.project.is_some() && self.memory_project().is_none() {
            return None;
        }
        self.workspace_head()
            .map(|head| head.workspace.as_str())
            .or_else(|| self.memory_context.as_ref()?.workspace_id.as_deref())
    }

    /// A session that only calls tools: a runner offers it `ctx_search`,
    /// `ctx_memory` and `ctx_note` without having Magic Context compact it, so
    /// it never had a Setup. Its tools read the project from the route; it has
    /// no transcript, views or summaries.
    pub fn tools_only(route: &Route, db: Option<Arc<ContextDb>>) -> Self {
        let request = SetupRequest::new(
            String::new(),
            cortexkit_role_compaction::setup::ModelRef::new(String::new(), String::new()),
            0,
            0,
            cortexkit_role_compaction::rules::ProviderRules::new(
                cortexkit_role_compaction::rules::SignedParts::None,
                cortexkit_role_compaction::rules::EditCost::Suffix,
            ),
            Vec::new(),
            0,
        );
        let mut session = Self::new(route, &request, Features::NONE, db);
        session.tools_only = true;
        if route.personal() {
            session.chat_scope = route.chat_scope.as_deref().cloned();
            if route.personal_worker() {
                session.preset = crate::catalog::Preset::Worker;
            }
        }
        session
    }

    /// Restore a chat for a job that has no runner route of its own, from
    /// what the stores hold of it. `summaries` is `None` without `mc.db`.
    pub(crate) fn restore_cold(
        key: &SessionRef,
        durable: crate::store::Durable,
        summaries: Option<crate::context_db::ReadableSummaries>,
        db: Option<Arc<ContextDb>>,
        store: Option<Arc<crate::store::Store>>,
    ) -> Self {
        let route = Route {
            session: key.clone(),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        let mut session = Self::tools_only(&route, db);
        if let Some(scope) = &durable.setup_scope {
            session.workdir.clone_from(&scope.workdir);
            session.project.clone_from(&scope.project);
            session.agent_id.clone_from(&scope.agent_id);
        }
        session.set_store(store);
        if let Some(summaries) = summaries {
            session.take_summaries(summaries);
        }
        session.restore(durable);
        session
    }

    /// Whether Magic Context compacts this session, including state restored
    /// before this process receives Setup, rather than only serving its tools.
    pub fn compacting(&self) -> bool {
        !self.tools_only
    }

    pub fn key(&self) -> &SessionRef {
        &self.key
    }

    /// Use the same preset and configuration policy as the runner's catalog.
    pub(crate) fn serves_tool(&self, name: &str, config: &crate::catalog::CatalogConfig) -> bool {
        if self.management == crate::management::Management::Nothing {
            return false;
        }
        if self.tools_only && matches!(name, "ctx_reduce" | "ctx_expand" | "ctx_keep") {
            return true; // These calls retain their explanatory tools-only refusal.
        }
        let mut config = config.clone();
        // A disabled memory tool has its own explanatory refusal. Preset
        // membership is still checked before that refusal is returned.
        if name == "ctx_memory" {
            config.memory_enabled = true;
        }
        crate::catalog::served_tools(
            self.preset,
            !self.tools_only && self.management.managed(),
            &serde_json::Map::new(),
            &config,
        )
        .iter()
        .any(|tool| tool.name == name)
    }

    /// What the session's settings depend on: its folder, its model
    /// as `provider/model`, and its usable window.
    pub fn config_inputs(&self) -> (Option<&str>, String, u64) {
        self.config_inputs_for(None)
    }

    /// The folder, model and usable window this job will run with: the
    /// incoming conditions when they are the current statement, otherwise
    /// the session's own.
    pub(crate) fn config_inputs_for(
        &self,
        incoming: Option<&Conditions>,
    ) -> (Option<&str>, String, u64) {
        let conditions = incoming
            .filter(|conditions| self.standing(conditions) == Some(Standing::Current))
            .unwrap_or(&self.conditions);
        let model = &conditions.model;
        (
            self.workdir.as_deref(),
            format!("{}/{}", model.provider, model.model),
            crate::pass::usable_window(conditions),
        )
    }

    pub(crate) fn config_project_id(&self) -> Option<&str> {
        self.project.as_ref().map(|project| project.id.as_str())
    }

    /// What must survive a restart, with the summary witness brought up to
    /// date first. A save that follows a moved cut then holds the new cut
    /// and its witness together, and the end-of-job save finds nothing new.
    pub(crate) fn durable_with_witness(&mut self) -> crate::store::Durable {
        self.refresh_witness();
        self.durable()
    }

    /// What Setup established about the payer of a new side chat.
    pub(crate) fn summary_payer(&self) -> crate::client::Payer {
        use crate::client::Payer;
        if self.personal() {
            return Payer::Unnamed;
        }
        let mut payer = Payer::summary(self.chat_scope.as_ref());
        match &mut payer {
            Payer::Chat(chat) => chat.session_id = Some(self.key.session.clone()),
            Payer::Unnamed if self.chat_scope.is_none() && self.chat_unscoped != Some(true) => {
                return Payer::UnknownChat(self.key.session.clone());
            }
            _ => {}
        }
        payer
    }

    pub(super) fn remember_chat_scope(&mut self, route: &Route) -> bool {
        let changed = (self.scope_was_saved
            || self.setup_scope.is_some()
            || self.chat_scope.is_some()
            || self.chat_unscoped.is_some())
            && self.personal() != route.personal();
        if changed {
            crate::personal::report_scope_change(&self.key);
            // A view whose delivery was not confirmed belongs to the old
            // kind of chat. Never replay it on the new scope.
            self.unconfirmed.clear();
            self.prepared_view = None;
            self.latest = None;
            self.latest_unknown = self.version > 0;
            self.baseline = None;
            self.next_baseline = None;
            self.fold_due = true;
            self.head_stale = true;
        }
        self.chat_scope = route.chat_scope.as_deref().cloned();
        self.chat_unscoped = self.chat_scope.is_none().then_some(true);
        changed
    }

    pub(crate) fn chat_scope(&self) -> Option<&crate::route::ChatScope> {
        self.chat_scope.as_ref()
    }

    pub(crate) fn personal(&self) -> bool {
        self.chat_scope.as_ref().is_some_and(|scope| scope.personal)
    }

    /// What must survive a restart.
    pub fn durable(&self) -> crate::store::Durable {
        let _timing = crate::notice_cost_timing::span("session.durable");
        crate::store::Durable {
            move_reply: None,
            command_answers: self.command_answers_for_save(),
            wrapup_target: self.wrapup_target.clone(),
            wrapup_history: self.wrapup_history,
            host_compaction: self.host_compaction.clone(),
            prepared_view: self.prepared_view.clone(),
            management: self.management,
            wrapup_retry: self.wrapup_retry.clone(),
            summarizer_status: self.summarizer_status.clone(),
            app: self.app.clone(),
            compaction: (!self.tools_only).then(|| (self.features, self.conditions.clone())),
            preset: (!self.tools_only).then(|| self.preset.as_str().to_owned()),
            setup_scope: self.setup_scope.clone(),
            chat_scope: self.chat_scope.clone(),
            chat_unscoped: self.chat_unscoped,
            pending_keep: self.pending_keep.clone(),
            keep_checkpoint: self.keep_checkpoint(),
            head_stale: self.head_stale,
            marker_possible: self.marker_possible,
            reminder_counter: self.reminder_counter,
            reminder_records: self.reminder_records.clone(),
            render_failed: self.render_failed.clone(),
            version: self.version,
            newest_applied: self.newest_applied,
            reading_stale: self.reading_stale,
            ignored_reading: self.ignored_reading,
            prompt_views_untrusted: self.prompt_views_untrusted,
            late_readings: self.late_readings.clone(),
            spent_reading: self.spent_reading,
            notes: self.notes.clone(),
            queued: self.queued.clone(),
            reclaim_bookmark: self.reclaim_bookmark,
            notice_reclaim_bookmark: self.reclaim_bookmark,
            swept_this_stay: self.swept_this_stay,
            keep_due: self.keep_due,
            kept_parts: self.kept_parts.clone(),
            emergency_latched: self.emergency_latched,
            keep_requested: self.keep_requested,
            baseline: self.baseline.clone(),
            nudges: self.nudges.clone(),
            clock_note: self.clock_note.clone(),
            cut: self.cut,
            pruned_turns: self.pruned_turns,
            caveman: self.caveman.clone(),
            drain: self.drain.clone(),
            no_progress: self.no_progress.clone(),
            floor_lifted_for: self.floor_lifted_for.clone(),
            floor_pending_for: self.floor_pending_for.clone(),
            unconfirmed: self.unconfirmed.clone(),
            summary_unshown: self.summary_unshown,
            move_floor: self.move_floor.clone(),
            signed_floor: self.signed_floor.clone(),
            numbers_unknown_tags: self.numbers_unknown_tags.clone(),
            summary_witness: self.witness.clone(),
            reverted_summaries: self.reverted_summaries,
        }
    }

    /// Take back what a previous ck-mc process saved for the session.
    pub fn restore(&mut self, mut durable: crate::store::Durable) {
        // The offline reply is not part of a serving session's state.
        durable.move_reply = None;
        // A live command rollback must not undo a Setup received in this worker.
        if self.setup_scope.is_none() {
            self.setup_scope = durable.setup_scope;
            self.chat_scope = durable.chat_scope;
            self.chat_unscoped = durable.chat_unscoped;
            self.scope_was_saved = true;
        }
        self.command_answers = durable.command_answers;
        self.wrapup_target = durable.wrapup_target;
        self.wrapup_history = durable.wrapup_history;
        self.host_compaction = durable.host_compaction;
        self.prepared_view = durable.prepared_view;
        self.management = durable.management;
        self.wrapup_retry = durable.wrapup_retry;
        if self.wrapup_target.is_some() && self.wrapup_retry.is_none() {
            self.stop_wrapup_retry();
        }
        self.summarizer_status = durable.summarizer_status;
        self.app = durable.app.clone();
        self.tools_only = false;
        if let Some(preset) = durable
            .preset
            .as_deref()
            .and_then(crate::catalog::Preset::parse)
        {
            self.preset = preset;
        }
        if let Some((features, conditions)) = durable.compaction {
            self.features = features;
            self.conditions = conditions;
        }
        self.pending_keep = durable.pending_keep;
        self.restore_keep_checkpoint(durable.keep_checkpoint);
        self.head_stale = durable.head_stale;
        self.marker_possible = durable.marker_possible;
        self.reminder_counter = durable.reminder_counter;
        self.reminder_records = durable.reminder_records;
        self.render_failed = durable.render_failed;
        self.version = durable.version;
        self.newest_applied = durable.newest_applied;
        self.reading_stale = durable.reading_stale;
        self.ignored_reading = durable.ignored_reading;
        self.prompt_views_untrusted = durable.prompt_views_untrusted;
        self.late_readings = durable.late_readings;
        self.spent_reading = durable.spent_reading;
        self.notes = durable.notes;
        self.queued = durable.queued;
        self.reclaim_bookmark = durable.reclaim_bookmark;
        self.swept_this_stay = durable.swept_this_stay;
        self.keep_due = durable.keep_due;
        self.kept_parts = durable.kept_parts;
        self.emergency_latched = durable.emergency_latched;
        self.keep_requested = durable.keep_requested;
        self.baseline = durable.baseline;
        self.nudges = durable.nudges;
        self.clock_note = durable.clock_note;
        self.cut = durable.cut;
        self.witness = durable.summary_witness;
        self.reverted_summaries = durable.reverted_summaries;
        self.leave_out_reverted();
        self.pruned_turns = durable.pruned_turns;
        self.caveman = durable.caveman;
        self.drain = durable.drain;
        self.no_progress = durable.no_progress;
        self.floor_lifted_for = durable.floor_lifted_for;
        self.floor_pending_for = durable.floor_pending_for;
        self.unconfirmed = durable.unconfirmed;
        // Whether the runner still holds a view it accepted before the
        // restart is unknown until Setup offers the view again (see
        // `Unconfirmed::accepted`).
        for pending in &mut self.unconfirmed {
            pending.before.notice_reclaim_bookmark = pending.before.reclaim_bookmark;
            pending.accepted = false;
            pending.excused.clear();
        }
        // Like refused_once, the retry guard survives in an unconfirmed
        // view's rollback snapshot, not in a separate store column.
        self.transcript_retry = self
            .unconfirmed
            .last()
            .and_then(|pending| pending.before.transcript_retry);
        self.summary_unshown = durable.summary_unshown;
        self.move_floor = durable.move_floor;
        self.signed_floor = durable.signed_floor;
        self.numbers_unknown_tags = durable.numbers_unknown_tags;
        // A view handed over before the restart is the one ck-mc expects
        // the runner to show; Setup settles it.
        self.latest = self.unconfirmed.last().map(|pending| pending.view.clone());
        // Views are cumulative, and ck-mc doesn't store the confirmed one:
        // it reads it back from the runner (`session.applied_view`). Until
        // that read succeeds no view is built, or the next one would carry
        // none of the earlier edits and every dropped part would come back.
        self.latest_unknown = self.latest.is_none() && self.version > 0;
        // Summaries that could not be read say nothing about the saved state.
        // The read that succeeds compares them (`summaries_ready`).
        if !self.summaries_unread {
            self.distrust_state_ahead_of_summaries();
        }
        self.share_baseline_text();
        // The first read after a restart starts at the cut: nothing before
        // it is visible to the model.
        self.index = Index::starting_at(self.cut.unwrap_or(1));
        self.index_ready = false;
    }

    /// Restore the transcript for a tool that arrived before the runner's
    /// first notice. This does not count as Setup in the current process.
    pub async fn restore_for_tools<C: RunnerClient>(&mut self, client: &C) {
        self.index_ready = self.read_until(client, None, true).await;
        if self.index_ready {
            self.note_keep_index();
        }
    }

    /// A retry after an unavailable transcript must actually read it again.
    /// A worker that already has its index answers without runner I/O.
    pub(crate) async fn ensure_recent_index<C: RunnerClient>(&mut self, client: &C) -> bool {
        if !self.index_ready {
            self.restore_for_tools(client).await;
        }
        self.index_ready
    }

    /// The session without what [`Session::resume_quiet`] reads again from
    /// the stores or builds again, when nothing of it is in flight; the
    /// session unchanged otherwise. It drops its summaries but the newest,
    /// the apps' projection but the head they read, and the caches derived
    /// from those, the summarizer's trigger window included. It keeps what
    /// its next job needs from the runner: the transcript index, the view
    /// and the caches that check the next one, so the resumed session reads
    /// nothing from the runner. Every other field stays as it is, those kept
    /// in memory only included (the statement epoch and stamp, the notice
    /// number, the account wait, the bound on an immediate retry and the
    /// rest), so the resumed session decides as one never freed. The apps'
    /// checkpoint is saved first: the projection is built again on resuming,
    /// and the apps read the saved one meanwhile.
    ///
    /// In flight means a view the runner has not confirmed or one waiting to
    /// be offered again, a summary run, a transcript held behind the
    /// summaries, ck-mc's newest view not being the one the runner last
    /// reported applying, or app decisions or a checkpoint not saved. An
    /// index or runner's view a failed read left unknown, and a session whose
    /// runner refused ck-mc as its compaction provider (`suspended`), are not
    /// in flight: the resumed session keeps them for its next job, as a
    /// session never freed does. What only the worker
    /// sees (its queue, its saved state, the search index) is the worker's
    /// to check.
    pub(crate) fn quiet_carry(mut self: Box<Self>) -> Result<QuietCarry, Box<Self>> {
        self.app_checkpoint_if_due(true);
        let quiet = self.compacting()
            && self.unconfirmed.is_empty()
            && !self.reoffer_pending
            && self.nothing_in_progress()
            // Without a view of ck-mc's (one another provider owns, or none)
            // there is no view to compare.
            && self
                .latest
                .as_ref()
                .is_none_or(|view| view.version == self.newest_applied);
        if !quiet {
            return Err(self);
        }
        self.drop_quiet_summaries();
        self.head_summaries = None;
        // Caches of what the summarizer's trigger derives from the index,
        // built again when it next looks.
        self.scan_counts = Default::default();
        self.due_window = Default::default();
        let head_read = std::mem::take(&mut self.app_projection.head_read);
        self.app_projection = Default::default();
        self.app_projection.head_read = head_read;
        self.app_decisions = Vec::new();
        Ok(QuietCarry(self))
    }

    /// No summary run and nothing it left to finish, no transcript held
    /// behind the summaries, and nothing of the apps' unsaved.
    fn nothing_in_progress(&self) -> bool {
        !self.summarizing
            && !self.has_pending_publication()
            && self.run_start.is_none()
            && self.reservation.is_none()
            && self.transcript_behind.is_none()
            && self.app_decisions_unsaved.is_empty()
            && self.app_snapshot_deadline().is_none()
    }

    /// Whether a session that [`Session::quiet_carry`] refused can be let go
    /// of whole, to come back from its saved state as after a restart of
    /// ck-mc. What keeps such a session is mostly a view the runner accepted
    /// and never reported applying, because its run ended first: the saved
    /// state holds that view, and Setup settles it. False while a summary, a
    /// "Summarize history" or a wait for an account belongs to it, which its
    /// worker still has to go on with.
    pub(crate) fn rests_on_saved_state(&self) -> bool {
        self.compacting()
            && self.nothing_in_progress()
            && self.following_restart.is_none()
            && self.wrapup_target.is_none()
            && !self.summaries_wait_for_account()
    }

    /// How many views the runner has not reported applying.
    pub(crate) fn unconfirmed_views(&self) -> usize {
        self.unconfirmed.len()
    }

    /// The session `carry` was made from, with what the stores hold of it
    /// read again: its summaries from `mc.db` and the apps' decisions
    /// from `sessions.db`. Nothing is read from the runner: the carry kept the
    /// transcript index and the view. Summaries that can't be read leave the
    /// session marked unread ([`Session::summaries_ready`]).
    pub(crate) fn resume_quiet(carry: QuietCarry) -> Self {
        let mut session = *carry.0;
        session.set_store(session.store.clone());
        session.summaries_unread = true;
        session.summaries_ready();
        session
    }

    /// Setup: take the conditions, and make sure ck-mc's view matches the one
    /// the runner applies (after a restart of either side it may not).
    ///
    /// A new session with a head and an empty transcript gets its first view
    /// right away. A runner that can use a view from Setup also gets a first
    /// view for an unanswered transcript if the head has something to show.
    /// Otherwise a notice can offer the first view after the model replies.
    ///
    /// Its end is logged with what it cost: a slow first step can wait on
    /// Setup's reads from the runner, and the line that opens Setup says
    /// nothing about them.
    pub async fn setup<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        route: &Route,
        request: &SetupRequest,
        features: Features,
    ) {
        self.setup_with_wait(client, settings, route, request, features, None)
            .await;
    }

    pub(crate) fn watch_setup_view(
        &mut self,
        seen: Arc<AtomicBool>,
        done: &mut Option<oneshot::Sender<()>>,
    ) {
        self.setup_view_seen = Some(seen);
        if !self.awaits_first_view() {
            self.note_setup_view();
        }
        if (self.prepared_view.is_none() && (!self.summaries.is_empty() || self.cut.is_some()))
            || self
                .setup_view_seen
                .as_ref()
                .is_some_and(|seen| seen.load(Ordering::Relaxed))
        {
            drop(done.take());
        }
    }

    pub(super) fn note_setup_view(&self) {
        if let Some(seen) = &self.setup_view_seen {
            seen.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) async fn setup_with_wait<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        route: &Route,
        request: &SetupRequest,
        features: Features,
        done: Option<oneshot::Sender<()>>,
    ) {
        let started = std::time::Instant::now();
        self.retry_named_notice = false;
        self.app_memory_packs
            .get_or_insert_with(|| crate::app_read::memory_packs(None));
        self.log_pack_at_setup(route);
        let before = self.runner_reads.counts();
        let late = std::mem::take(&mut self.late_statements);
        self.read_wait.begin_setup();
        self.set_up(client, settings, route, request, features)
            .await;
        // The runner's Setup call waits for a first view, not for the media
        // reads below.
        drop(done);
        self.check_media_texts();
        self.read_ahead_for_media(client).await;
        self.read_wait.end_setup();
        if !self.summaries_unread {
            self.wrapup_timer_ready = true;
            self.restore_wrapup_progress(crate::summary::account_wait::now_ms());
        }
        let read = self.runner_reads.since(before);
        tracing::info!(
            session = %self.key.session,
            elapsed_ms = %started.elapsed().as_millis(),
            read_count = %read.reads,
            entry_count = %read.entries,
            applied_view = %read.read_back(),
            late_notice_count = %late,
            "ck-mc: session: setup done"
        );
    }

    fn log_pack_at_setup(&mut self, route: &Route) {
        let pack = crate::memory_categories::pack_state(self.memory_context.as_ref());
        let previous = self.setup_pack_state.replace(pack.state);
        if previous == Some(pack.state)
            || (pack.reason.is_none() && previous.is_none_or(|state| state == "chosen"))
        {
            return;
        }
        let project = route
            .project
            .as_ref()
            .map(|project| project.id.as_str())
            .or_else(|| self.memory_context.as_ref()?.project_id.as_deref())
            .unwrap_or("unknown");
        tracing::info!(
            session = %self.key.session,
            %project,
            state = %pack.state,
            reason = %pack.reason.unwrap_or("This session's memory pack is usable"),
            "ck-mc: session: memory pack state"
        );
    }

    /// What [`Session::setup`] does, with every early return.
    pub(super) async fn set_up<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        route: &Route,
        request: &SetupRequest,
        features: Features,
    ) {
        let statement_epoch = request
            .statement_epoch
            .as_deref()
            .map(|epoch| epoch.chars().take(8).collect::<String>())
            .unwrap_or_else(|| "none".into());
        let statement_stamp = request
            .statement_seq
            .map(|stamp| stamp.to_string())
            .unwrap_or_else(|| "none".into());
        tracing::info!(
            session = %self.key.session,
            harness = %self.key.harness,
            preset = %request.preset,
            provider = %request.model.provider,
            model = %request.model.model,
            child_harness = %request.child_harness.as_deref().unwrap_or("none"),
            window_tokens = request.context_window,
            reserve_tokens = request.output_reserve,
            applied_view = ?request.applied_view.as_ref().map(|view| view.version),
            %statement_epoch,
            %statement_stamp,
            "ck-mc: session: setup"
        );
        if let Some(db) = &self.db {
            if let Err(error) = db.with_connection(|conn| {
                crate::agent_data::restored_baseline::used(
                    conn,
                    &self.key.harness,
                    &self.key.session,
                )
            }) {
                tracing::warn!(session = %self.key.session, %error, "ck-mc: could not clear the backup baseline of a session in use");
            }
        }
        // Summaries a resume could not read again are read first; until
        // then the worker holds Setup's transcript work. The scope is a
        // separate fact from this call's bind and can let a waiting summary
        // retrieve its result.
        let kind_changed = self.remember_chat_scope(route);
        client.runner_scope(&self.key, self.chat_scope.as_ref());
        if let Some(scope) = self.chat_scope.as_ref().filter(|scope| !scope.personal) {
            client.note_chat_scope(&self.key, scope).await;
        }
        if !self.summaries_ready() {
            return;
        }
        self.features = if self.management.managed() {
            features
        } else {
            Features::NONE
        };
        self.preset = crate::catalog::Preset::parse(&request.preset).expect("validated preset");
        self.tools_only = false;
        self.suspended = false;
        self.suspended_reason = None;
        self.reduce_reminder_plan.setup();
        // A new Setup can follow a plan change or a runner restart, so a plan
        // that refused the clock note may hold it now: the next due tool turn
        // tries once more.
        self.clock_note.refused = false;
        self.conditions = conditions_of(request);
        self.limits = crate::reads::Limits::from_setup(request.limits.as_ref());
        // Setup states the session as it is now: its epoch and stamp replace
        // the held ones, even when the stamp is lower than one taken before
        // (a runner restored from a backup). Without them, statements are
        // taken in arrival order again.
        self.statement_seq = request.statement_seq;
        self.statement_epoch = request.statement_epoch.clone();
        self.statement_late = false;
        self.forget_refusal();
        // Setup is the runner's statement afresh: a floor a refusal showed
        // it contradicting is taken again if this Setup names it.
        self.disproved_floor = None;
        // Setup is where a session without a summarizer tries views again
        // after one was refused for history without part numbers.
        self.numbers_views_held = false;
        // Setup carries no reading, so none is stale. A runner that named
        // views it had already replaced is trusted again: Setup starts its
        // reports afresh.
        self.reading_stale = false;
        self.ignored_reading = None;
        self.prompt_views_untrusted = false;
        self.late_readings.clear();
        self.child_harness = request.child_harness.clone();
        self.view_anchor = request.view_anchor == Some(true);
        self.undeliverable_reminders.clear();
        self.index
            .note_sealed_through(request.sealed_through.as_ref().map(|at| at.ordinal));
        self.project = route.project.clone();
        self.workdir = folder_of(route);
        self.agent_id = route.agent_id.clone().filter(|_| !route.personal());
        self.notice_keep = false;
        self.notice_keep = client.notice_keep(&self.key).await;
        self.setup_scope = Some(crate::store::SetupScope {
            workdir: self.workdir.clone(),
            project: self.project.clone(),
            agent_id: self.agent_id.clone(),
        });
        self.seq = 0;
        if !self.management.managed() {
            self.setup_host_mode(client, settings, request).await;
            return;
        }
        self.note_host_compaction(
            request.host_compacted_through.as_ref(),
            request.applied_view.as_ref(),
        );
        self.note_transcript_growth(request.newest.as_ref());
        if self.waiting_for_adoption() {
            self.index_ready = false;
            return;
        }
        // Before anything is offered, settled or read: a transcript that no
        // longer holds the summaries' history holds the session here, with
        // its state as it was.
        let check = self.check_summaries(client).await;
        let forget_from = match check {
            SummaryCheck::Behind { failed } => {
                self.hold_transcript_behind(failed, request.newest.as_ref());
                return;
            }
            // A failed read proves nothing, so a held session stays held.
            SummaryCheck::ReadFailed { .. } if self.transcript_behind.is_some() => return,
            // The check is owed. A refused read of the cut message may be
            // stood in for from inside the runner's window; then the index
            // holds the cut message by its anchor and is read from the
            // message after it, without reading the cut message again now.
            SummaryCheck::ReadFailed { cut_refused } => {
                self.owed.check_unanswered = true;
                match cut_refused {
                    Some(refusal) if self.stand_in(client, &refusal).await => {
                        self.anchor_cut_message();
                        Some(None)
                    }
                    _ => None,
                }
            }
            SummaryCheck::Whole { forget_from } => {
                self.owed.check_unanswered = false;
                self.note_check_answered();
                self.release_transcript_hold();
                Some(forget_from)
            }
        };
        self.app_resume_head();
        // The newest view the runner reported applying before this Setup.
        // After a restart ck-mc holds no copy of it, only its version.
        let applied_before = self.newest_applied;
        self.settle_unconfirmed(request.applied_view.as_ref(), &[]);
        // Before anything is offered: a view offered again must meet the
        // floor too.
        self.load_move_floor(client).await;
        self.judge_acceptance_afresh();
        self.offer_unconfirmed_again(client, StatedView::Now(request.applied_view.as_ref()))
            .await;
        let lost = self.runner_lost_view_at_setup(request.applied_view.as_ref(), applied_before);
        let Some(forget_from) = forget_from else {
            self.index_ready = false;
            return;
        };
        if let Some(ordinal) = forget_from {
            self.invalidate_transcript_from(ordinal);
        }
        let force = !self.index_ready || !self.index.entries().is_empty();
        let after = self.index.base().checked_sub(1).filter(|n| *n > 0);
        self.index_ready = self
            .refresh_at_setup(client, request.newest.as_ref(), force, after)
            .await;
        if !self.index_ready {
            if self.adoption_retry.is_some() {
                self.defer_adoption();
            }
            return;
        }
        let pack_loading = self
            .memory_context
            .as_ref()
            .is_some_and(|pack| pack.loading);
        // A chat with summaries never gets here as unanswered: its history
        // holds an answer, or its index starts behind the summaries.
        let first_view = request.newest.is_some()
            && request.view_in_setup == Some(true)
            && request.applied_view.is_none()
            && lost.is_none()
            && self.features.summarizer
            && !pack_loading
            && self.may_try_first_view()
            && self.unanswered()
            && self.has_head_to_show(settings);
        // An owed check is answered by the read when it returned the message
        // the newest summary ends on.
        self.settle_owed_check(client, request.newest.as_ref())
            .await;
        if !self.index_ready {
            return;
        }
        self.clear_cut_contradiction();
        self.debug_assert_cut_held();
        // The floor names an entry, so it is taken once the read holds it.
        self.take_signed_floor();
        self.place_host_wrapup();
        // A process can stop after the runner changed an older tool result but
        // before the background dirty mark was committed. On Setup, reconcile
        // the raw entries loaded from the summary cut through the newest row,
        // as well as the durable archive boundary. Nothing before that cut can
        // still carry a mutable raw tool result.
        self.search_reconcile_from = Some(self.index.base());
        // After the read, so the cut message of the view the runner applies
        // is in the index.
        if self.runner_differs(request.applied_view.as_ref()) {
            if request.applied_view.is_none() {
                // Setup already tells us there is no applied view to read.
                self.install_applied_view(client, AppliedViewAnswer::new())
                    .await;
            } else {
                self.adopt_runner_view(client).await;
            }
            if !self.index_ready {
                return;
            }
        }
        self.settle_spent_reading(request.applied_view.as_ref());
        self.forget_omitted();
        self.note_keep_index();
        if let Some(view) = &self.latest {
            self.view_validation.prime(self.index.entries(), view);
        }
        if self.offer_prepared_view(client, settings).await {
            return;
        }
        let owner_changed = kind_changed || self.agent_head_owner_changed();
        self.app_projection.head_read.ready = !self.latest_unknown && !owner_changed;
        if owner_changed {
            self.fold_due = true;
            self.head_stale = true;
            let (view, _) = self.build_now(client, settings).await;
            if let Some(view) = view {
                self.publish(client, view).await;
            }
            return;
        }
        // Empty transcripts still get a first view even when the runner
        // doesn't look for one during Setup.
        if self.host_handover_due() {
            self.hand_over_host_view(client, settings).await;
        } else if first_view
            || (request.newest.is_none() && self.features.summarizer && self.latest.is_none())
        {
            let (view, _) = self.build_now(client, settings).await;
            if let Some(view) = view {
                self.publish(client, view).await;
            }
        } else if let Some(current) = lost {
            self.offer_at_setup(client, settings, request.applied_view.as_ref(), current)
                .await;
        }
    }

    /// A partial index cannot establish that no model has answered: any
    /// assistant entries could be in the prefix it left out.
    fn unanswered(&self) -> bool {
        self.index.start() == 1
            && self
                .index
                .entries()
                .iter()
                .all(|entry| entry.role != Role::Assistant)
    }

    /// The chat is about to be set up here without a saved state. With
    /// summaries it was served somewhere else before: a move from another
    /// computer or an archive brings the summaries, not the state, and a
    /// restore can lose the state alone. The view the chat worked with
    /// belongs to the runner, which may not have brought it along. Then the
    /// next request would hold the whole history in full, or the host,
    /// holding a compaction marker for that view, would take no step at all.
    /// So the chat counts as one whose view can be lost, and its first Setup
    /// offers one if the runner applies none.
    pub(crate) fn arrived_without_state(&mut self) {
        self.marker_possible = !self.summaries.is_empty();
    }

    /// Whether Setup finds that the runner lost ck-mc's view, once Setup has
    /// settled the views and offered a waiting one again. Only a session whose
    /// host may hold a compaction marker counts (`marker_possible`): one that
    /// never had a view of ck-mc's applied, installed by a move, or left
    /// behind by one (see [`Session::arrived_without_state`]), renders
    /// unreduced and keeps sending notices, so its summaries wait for the
    /// next permitted rebuild, and Setup doesn't rewrite the request bytes the
    /// provider has cached for it. Such a runner lost the view when it applies
    /// none, whatever ck-mc's own record says, or one older than ck-mc's
    /// newest view that it applied or was handed. `applied_before` is the
    /// newest view the runner reported applying before this Setup, which is
    /// all ck-mc knows of its confirmed view after a restart. A view the
    /// runner took on this Setup's offer again counts as held, and so does one
    /// whose offer again is still waiting for an answer or for the runner to
    /// place its cut. Returns ck-mc's current view's version (0 for none) when
    /// the runner lost it.
    fn runner_lost_view_at_setup(
        &self,
        applied: Option<&AppliedView>,
        applied_before: u64,
    ) -> Option<u64> {
        if !self.marker_possible
            || self.reoffer_pending
            || self
                .unconfirmed
                .last()
                .is_some_and(|pending| pending.accepted)
        {
            return None;
        }
        let current = match &self.latest {
            Some(view) => view.version,
            None if self.latest_unknown => applied_before,
            None => 0,
        };
        applied
            .is_none_or(|applied| applied.version < current)
            .then_some(current)
    }

    /// Setup found that the runner lost ck-mc's view (see
    /// [`Session::runner_lost_view_at_setup`]), and it has read the transcript
    /// and taken the view the runner applies. A session past its host's
    /// compaction marker (written at an applied view's cut, after which the
    /// host no longer loads the messages before it), or moved in from
    /// another host, takes no step until a view applies, so no notice may
    /// come to offer one: Setup builds and offers it itself, whatever the
    /// usage, and whatever the bound on such offers says (see
    /// `lost_view_offers`). When the runner applies none, a refused view
    /// stays due on later notices, within that bound. Only a session with a
    /// summarizer renders a head, and only one with summaries or a cut has
    /// history to serve. When the runner applies a view, one another
    /// provider owns is left to it, and none is built while ck-mc couldn't
    /// read the runner's view back.
    async fn offer_at_setup<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        applied: Option<&AppliedView>,
        current: u64,
    ) {
        if !self.features.summarizer || (self.summaries.is_empty() && self.cut.is_none()) {
            return;
        }
        match applied {
            None => self.lost_view_due = true,
            Some(_)
                if self.latest_unknown || (self.latest.is_none() && self.newest_applied != 0) =>
            {
                return;
            }
            Some(_) => {}
        }
        let applying = applied.map_or_else(
            || "no view".to_owned(),
            |view| format!("view {}", view.version),
        );
        let newest = match current {
            0 => "none".to_owned(),
            version => format!("view {version}"),
        };
        tracing::info!(
            session = %self.key.session,
            applied_view = %applying,
            newest_view = %newest,
            "ck-mc: session: Setup found the runner applying a view where its host may hold a compaction marker; the history head is rebuilt and offered now"
        );
        let (view, _) = self.build_now(client, settings).await;
        if let Some(view) = view {
            self.record_lost_view_offer(&view);
            self.publish(client, view).await;
        }
    }
}
