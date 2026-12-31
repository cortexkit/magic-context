//! Rides, and building and sealing the views a pass produces.

use super::*;
use cortexkit_role_compaction::media::MediaOver;
use cortexkit_role_compaction::part::Seal;
use cortexkit_role_compaction::rules::SignedParts;

enum Sealed {
    Done(Option<View>),
    Unchanged,
    RetryWithoutCut,
}

#[derive(Clone, Copy)]
enum BuildCause<'a> {
    Ordinary,
    Ride(Option<&'a [MediaOver]>),
    WrapupRelease,
}

/// The size an over-limit ride's emergency drop works from.
#[derive(Clone, Copy)]
pub(super) enum RefusalBasis {
    /// One number for the whole request: the count the provider stated, or,
    /// without one, the usable window or a larger last reading. The drop
    /// infers the fixed part as what the transcript does not explain.
    Total(u64),
    /// The module's own count of the request it served, used when the
    /// provider stated none and this count is the largest number known. Its
    /// fixed part is counted, not inferred.
    Own {
        count: lanes::SizedRequest,
        surface_tokens: u64,
    },
}

impl RefusalBasis {
    pub(super) fn tokens(self) -> u64 {
        match self {
            Self::Total(tokens) => tokens,
            Self::Own { count, .. } => count.prompt_tokens,
        }
    }
}

impl Session {
    /// Offer a copied chat its first view. A fork tries its origin's frozen
    /// head twice before rendering one afresh; a moved chat renders at once.
    /// After three refusals, normal head repair can go on without the edits.
    pub(super) async fn offer_prepared_view<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
    ) -> bool {
        let Some(mut prepared) = self.prepared_view.take() else {
            return false;
        };
        let mut ops = prepared.ops.clone();
        if !prepared.frozen {
            self.fold_due = true;
            let (mut head, _) = self.history_ops(settings, false);
            head.append(&mut ops);
            ops = head;
        }
        if !ops.is_empty() {
            let delivered = match self.seal(ops, &[]) {
                Some(view) => self.publish(client, view).await,
                None => false,
            };
            if !delivered {
                prepared.tries += 1;
                if prepared.tries == 3 {
                    tracing::warn!(session = %self.key.session, "ck-mc: session: the runner did not take the copied chat's first view; the chat goes on with a new one");
                    self.fold_due = true;
                    self.head_stale = true;
                    return false;
                }
                if prepared.tries == 2 {
                    prepared.frozen = false;
                    prepared
                        .ops
                        .retain(|op| matches!(op, EditOp::Drop { .. } | EditOp::Replace { .. }));
                }
                self.prepared_view = Some(prepared);
            }
        }
        true
    }

    /// The view that answers a ride, if any. When the ride's request does not
    /// fit even then, a summary is asked for ([`Session::refusal_summary`]).
    pub fn ride(&mut self, settings: &Settings, ride: &RideRequest) -> Option<View> {
        crate::build_timing::begin(&self.key);
        let view = self.ride_view(settings, ride);
        self.settle_refusal();
        crate::build_timing::built("ride", view.as_ref());
        view
    }

    /// A changed prefix or a request that does not fit lets the pass rebuild.
    /// A media-limit ride lets answered media in the protected tail go, but
    /// does not count as a context-window overflow. Cache-state and soft
    /// window-budget signals land only what a notice would.
    fn ride_view(&mut self, settings: &Settings, ride: &RideRequest) -> Option<View> {
        if !self.management.managed() {
            return self.ride_additive_head(settings, ride);
        }
        // No view is built on summaries a resume could not read again.
        if !self.summaries_ready() {
            return None;
        }
        // Whether the ride belongs to the session as ck-mc holds it comes
        // first, before anything in it is taken.
        let Some(standing) = self.standing(&ride.conditions) else {
            self.log_foreign("ride", &ride.conditions);
            return None;
        };
        if !self.index_ready || self.suspended {
            return None;
        }
        let previous = reading_of(&self.conditions);
        let was_stale = self.reading_stale;
        self.take_conditions("ride", standing, &ride.conditions);
        let stated = StatedView::of(standing, ride.applied_view.as_ref());
        self.take_signed_floor();
        // A late ride's own reading was not taken, so it is not named as
        // the last prompt.
        let last_prompt = match standing {
            Standing::Current => format!("{:?}", ride.conditions.last_prompt_tokens),
            Standing::Older { .. } => "late, reading ignored".to_owned(),
        };
        tracing::info!(
            session = %self.key.session,
            causes = ?ride.causes,
            request_tokens = ?ride.request_tokens,
            last_prompt_tokens = %last_prompt,
            applied_view = ?ride.applied_view.as_ref().map(|view| view.version),
            "ck-mc: session: the runner requested a ride"
        );
        self.settle_stated(stated, &[], None);
        // A provider refusal still permits reclaim when the last reading is
        // stale: the refused request did not fit under the current view.
        let judged = self.judged_view(stated);
        match standing {
            Standing::Current => self.judge_reading(previous, judged.as_ref()),
            Standing::Older { .. } => self.judge_held_reading(was_stale, judged.as_ref()),
        }
        self.end_pressure_stay_below(settings, standing);
        let over_limit = ride
            .has(RideCause::OverLimit)
            .then(|| self.judge_refusal(ride, standing))
            .flatten();
        let media_ride = ride.has(RideCause::MediaOverLimit).then(|| match standing {
            Standing::Current => ride.media_over.as_deref().unwrap_or_default(),
            Standing::Older { .. } => &[],
        });
        // Only a cause that changes the request's bytes before the
        // conversation, or a changed service priority, folds the head for
        // free. A forgotten cache (expiry, a chain reset, an account switch,
        // an unknown cause) adds nothing to any ride, whatever it comes with:
        // `[over_limit, chain_reset]` is `[over_limit]`. Re-rendering `m[0]`
        // there would invalidate every signed thinking block, and the request
        // fits without it.
        let prefix_changes = ride
            .causes
            .iter()
            .any(|cause| match pass::ride_cause_kind(cause) {
                pass::RideCauseKind::PrefixChanges => true,
                pass::RideCauseKind::PriorityChanges => {
                    !self.signed_thinking_held(&self.pressure(), settings)
                        && !self.signed_thinking_unjudged()
                }
                _ => false,
            });
        let permitted = if over_limit.is_some() || media_ride.is_some() || prefix_changes {
            // A settings change `m[0]` depends on folds in the same rewrite,
            // as on a notice.
            if prefix_changes || self.head_shape_changed(settings) {
                self.fold_due = true;
            }
            true
        } else {
            // Cache-state and soft-budget signals add no permission: the pass
            // rebuilds only if a notice with these conditions would.
            self.rebuild_permitted(settings)
        };
        if !permitted {
            tracing::info!(
                session = %self.key.session,
                causes = ?ride.causes,
                "ck-mc: session: ride adds no rebuild permission; the current view stays"
            );
            return None;
        }
        // A `ctx_keep` waiting for the next notice lands in this rewrite. On a
        // ride that answers nothing it stays waiting for that notice.
        let kept = self.ready_keep(false).cloned();
        let (view, _) = self.build_as(
            settings,
            over_limit,
            prefix_changes,
            kept.as_ref(),
            false,
            BuildCause::Ride(media_ride),
        );
        if view.is_none() && media_ride.is_some() {
            self.media_texts = MediaTexts::Read;
        }
        self.accept_ride(view?)
    }

    pub(super) fn accept_ride(&mut self, view: View) -> Option<View> {
        // The size limit holds for a view in a ride's answer as for a pushed
        // one (compaction contract V5); an oversized one is answered as nothing.
        if self.refuse_oversized(&view) {
            return None;
        }
        self.accept(view.clone());
        // The runner takes a ride's view with the answer, so this is where it
        // is accepted; it logs the same line as a pushed view. An answer that
        // never reaches the runner rolls the view back
        // ([`Session::ride_undelivered`]).
        self.runner_holds(view.version);
        self.log_view_accepted(&view, None);
        Some(view)
    }

    /// The size to work from when a provider refused a request for its size
    /// and stated no count: the largest of the usable window, the last
    /// provider reading and the module's own count of what it served.
    pub(super) fn estimate_refused_request(&self) -> RefusalBasis {
        // A refusal says the request exceeded the window, not by how much.
        // Tool output added since the last reading can put the real request
        // far above the window, and a drop sized from the window alone then
        // removes too little, so the next request is refused again.
        let floor = pass::usable_window(&self.conditions)
            .max(self.conditions.last_prompt_tokens.unwrap_or(0));
        let surface_tokens = [self.surface_tokens.0, self.surface_tokens.1]
            .into_iter()
            .flatten()
            .fold(0u64, |sum, surface| sum.saturating_add(surface.count));
        let rendered = self.rendered_view(self.latest.as_ref());
        let count = self.size_served_request(
            rendered.iter().flat_map(|v| &v.edits).map(|e| &e.op),
            surface_tokens,
        );
        tracing::info!(
            session = %self.key.session,
            floor_tokens = %floor.max(count.prompt_tokens),
            own_tokens = %count.prompt_tokens,
            own_fixed_tokens = %count.fixed_tokens,
            "ck-mc: session: over_limit without request_tokens; using a request floor"
        );
        if count.prompt_tokens > floor {
            RefusalBasis::Own {
                count,
                surface_tokens,
            }
        } else {
            RefusalBasis::Total(floor)
        }
    }

    /// The module's own count of a request: the indexed parts the given
    /// edits still serve, the history head they insert, and the system and
    /// tool-definition counts the runner reported (`surface_tokens`). The
    /// head and those surfaces are the fixed part.
    pub(super) fn size_served_request<'a>(
        &self,
        ops: impl IntoIterator<Item = &'a EditOp>,
        surface_tokens: u64,
    ) -> lanes::SizedRequest {
        let (parts, head) = self.served_costs_with(ops, self.count_served_text());
        let fixed_tokens = head.saturating_add(surface_tokens);
        let prompt_tokens = parts
            .values()
            .copied()
            .fold(fixed_tokens, u64::saturating_add);
        lanes::SizedRequest {
            prompt_tokens,
            fixed_tokens,
        }
    }

    /// Counts text ck-mc wrote into the view, in the model's own tokens.
    /// Only that text needs conversion. Runner counts already describe the
    /// model, and indexed fallback weights must match the weights the
    /// selector can reclaim.
    pub(super) fn count_served_text(&self) -> impl Fn(&str) -> u64 {
        use crate::calibration::LocalMass;

        let counter = self.counter();
        let calibration = counter.calibration();
        move |text| {
            calibration.provider_mass(
                LocalMass {
                    prose: counter.count(text) as f64,
                    ..LocalMass::default()
                },
                false,
            ) as u64
        }
    }

    /// The first view of a moved session: the history head and a cut through
    /// at most `cut` (ordinal, message id). The caller keeps the newest entry
    /// visible; summary coverage can shorten that cut further, so unsummarized
    /// entries never disappear. The session records the view as current; the
    /// runner's move tool installs it before Setup.
    pub fn first_view_after_move(
        &mut self,
        settings: &Settings,
        cut: Option<(u64, &str)>,
    ) -> Result<View, String> {
        self.first_move_view(settings, cut, None)
    }

    pub(crate) fn prepare_move_view(
        &mut self,
        settings: &Settings,
        cut: Option<(u64, &str)>,
        summaries: Vec<crate::context_db::StoredCompartment>,
        stretches: &[crate::summary::stretch::HistoryStretch],
    ) -> Result<View, String> {
        self.summaries.replace(summaries);
        self.app_projection.summaries_dirty = true;
        self.first_move_view(settings, cut, Some(stretches))
    }

    pub(crate) fn prepare_closed_move_view(
        &mut self,
        settings: &Settings,
        cut: Option<(u64, &str)>,
        border: Option<(u64, &str)>,
        summaries: Vec<crate::context_db::StoredCompartment>,
        stretches: &[crate::summary::stretch::HistoryStretch],
        tail: Vec<EditOp>,
    ) -> Result<View, String> {
        let no_summaries = summaries.is_empty();
        self.summaries.replace(summaries);
        self.app_projection.summaries_dirty = true;
        self.fold_due = true;
        let mut ops = self.render_head_with_stretches(settings, false, Some(stretches));
        // A chat without a cut can have nothing to show: no summary yet, no
        // memories and no documents.
        let empty = cut.is_none()
            && no_summaries
            && self
                .next_baseline
                .as_ref()
                .is_some_and(|baseline| baseline.m0.as_ref() == head::HISTORY_EMPTY);
        if empty {
            ops.clear();
        } else if self.next_baseline.is_none() || !ops.iter().any(head::is_head) {
            return Err(
                "history_head_unavailable: cannot render the moved session's history head".into(),
            );
        }
        let view = self.seal_first_move_view(cut, ops, tail);
        // The mover installs this view. Only history through the border is
        // unavailable on the destination; the remaining cut can be rebuilt.
        self.set_move_floor(border);
        Ok(view)
    }

    fn first_move_view(
        &mut self,
        settings: &Settings,
        cut: Option<(u64, &str)>,
        stretches: Option<&[crate::summary::stretch::HistoryStretch]>,
    ) -> Result<View, String> {
        let covered = self.last_summary_ordinal().zip(self.last_summary_end());
        let cut = cut.and_then(|cut| {
            covered.as_ref().map(|(ordinal, mid)| {
                if cut.0 > *ordinal {
                    (*ordinal, mid.as_str())
                } else {
                    cut
                }
            })
        });
        self.fold_due = true;
        let ops = if stretches.is_some() {
            self.render_head_with_stretches(settings, false, stretches)
        } else {
            self.render_head(settings)
        };
        if self.next_baseline.is_none() || !ops.iter().any(head::is_head) {
            return Err(
                "history_head_unavailable: cannot render the moved session's history head".into(),
            );
        }
        Ok(self.seal_first_move_view(cut, ops, Vec::new()))
    }

    pub(crate) fn first_import_view(
        &mut self,
        settings: &Settings,
        cut: Option<(u64, &str)>,
        summaries: Vec<crate::context_db::StoredCompartment>,
        tail: Vec<EditOp>,
    ) -> Result<View, String> {
        let no_summaries = summaries.is_empty();
        self.summaries.replace(summaries);
        self.app_projection.summaries_dirty = true;
        self.fold_due = true;
        let mut ops = self.render_head(settings);
        // A successful fold can produce no head edits when there is nothing
        // to show. A failed fold cannot authorize hiding any raw history.
        let Some(baseline) = &self.next_baseline else {
            return Err(
                "history_head_unavailable: cannot render the imported session's history head"
                    .into(),
            );
        };
        if no_summaries && baseline.m0.as_ref() == head::HISTORY_EMPTY {
            ops.clear();
        }
        // The import plan already validated the cut against the copied
        // ranges. Detached summaries do not authorize a cut.
        Ok(self.seal_first_move_view(cut, ops, tail))
    }

    fn seal_first_move_view(
        &mut self,
        cut: Option<(u64, &str)>,
        mut ops: Vec<EditOp>,
        tail: Vec<EditOp>,
    ) -> View {
        if let Some((_, mid)) = cut {
            ops.push(EditOp::Cut {
                through: mid.to_string(),
            });
        }
        ops.extend(tail);
        let version = self.version + 1;
        let view = View::seal(
            version,
            ops.into_iter()
                .map(|op| cortexkit_role_compaction::view::Edit::new(version, op))
                .collect(),
        );
        self.app_capture_head(&view);
        if let Some(next) = self.next_baseline.take() {
            self.baseline = Some(next);
            self.fold_due = false;
        }
        self.version = version;
        self.cut = cut.map(|(ordinal, _)| ordinal);
        self.set_move_floor(cut);
        // The move installs this view, and the host may stop loading the
        // messages before its cut, as for a view the runner applied.
        self.marker_possible = true;
        self.index = Index::starting_at(self.cut.unwrap_or(1));
        self.latest = Some(view.clone());
        view
    }

    /// A spent emergency batch waits for another rewrite, but an over-limit
    /// request must reclaim even when the pressure episode is already spent.
    pub(super) fn emergency_drop_allowed(
        &self,
        settings: &Settings,
        over_limit: bool,
        priced: bool,
    ) -> bool {
        over_limit
            || (pass::in_force_band(&self.pressure(), settings)
                && (priced || !self.emergency_latched))
    }

    /// Credit only what this pass stops sending: queued drops and, when the
    /// cut moves, the net saving after replacing the old head and cut. Comparing
    /// total served costs counts overlapping removals once and charges the new
    /// head instead of treating summarized text as fixed provider overhead.
    /// A head-only refresh deliberately gets no credit, keeping the history
    /// accounting change confined to passes that move the cut. Routine cleanup
    /// is excluded because the emergency selector plans before it.
    pub(super) fn emergency_removed_tokens(
        &self,
        history: &[EditOp],
        queued_ops: &[EditOp],
    ) -> u64 {
        self.emergency_removed_before(history, queued_ops, None)
    }

    /// [`Session::emergency_removed_tokens`], counting only messages before
    /// the ordinal `newer_from`: a provider reading never held the later
    /// ones, so removing them takes nothing off it.
    pub(super) fn emergency_removed_before(
        &self,
        history: &[EditOp],
        queued_ops: &[EditOp],
        newer_from: Option<u64>,
    ) -> u64 {
        let previous = || self.latest.iter().flat_map(|v| &v.edits).map(|e| &e.op);
        let Some((cut_moves, replay)) = self.emergency_replay(previous(), history, queued_ops)
        else {
            return 0;
        };
        let (mut before, old_head) = self.served_costs(previous());
        let (mut after, new_head) = self.served_costs(replay);
        if let Some(from) = newer_from {
            let measured = |key: &lanes::PartKey| {
                self.index
                    .ordinal_of(&key.0)
                    .is_some_and(|ordinal| ordinal < from)
            };
            before.retain(|key, _| measured(key));
            after.retain(|key, _| measured(key));
        }
        if !cut_moves {
            return before
                .iter()
                .map(|(key, old)| old.saturating_sub(after.get(key).copied().unwrap_or(0)))
                .sum();
        }
        (before.values().sum::<u64>() + old_head)
            .saturating_sub(after.values().sum::<u64>() + new_head)
    }

    fn emergency_replay<'a>(
        &self,
        previous: impl Iterator<Item = &'a EditOp> + Clone,
        history: &'a [EditOp],
        queued_ops: &'a [EditOp],
    ) -> Option<(bool, impl Iterator<Item = &'a EditOp>)> {
        let old_cut = previous.clone().find_map(|op| match op {
            EditOp::Cut { through } => Some(through),
            _ => None,
        });
        let new_cut = history.iter().find_map(|op| match op {
            EditOp::Cut { through } => Some(through),
            _ => None,
        });
        // Without a replacement cut, the builder carries the old one until
        // the last summary is retired; missing history ops do not undo it.
        let cut_moves = old_cut != new_cut && (new_cut.is_some() || self.summaries.is_empty());
        (cut_moves || !queued_ops.is_empty()).then_some((
            cut_moves,
            previous
                .filter(move |op| {
                    !cut_moves || (!head::is_head(op) && !matches!(op, EditOp::Cut { .. }))
                })
                .chain(history.iter().filter(move |_| cut_moves))
                .chain(queued_ops.iter()),
        ))
    }

    /// A pass with permission to rebuild: every lane adds the parts it wants
    /// gone, and one view carries them. `None` when no lane has work.
    ///
    /// A view that fails ck-mc's own checks is a bug in a lane. It is logged
    /// and the work it held is dropped, so the same failure does not repeat
    /// on every pass.
    ///
    /// `over_limit` is set when the runner asked for a view because its next
    /// request was refused for length, and carries the provider's stated count
    /// or a lower bound from the usable window and last reading. The
    /// emergency drop then runs whatever the usage, and the protections that
    /// can yield do. `prefix_changes` is set on a ride whose request's bytes
    /// before the conversation change anyway, so the cache is lost whether or
    /// not a view follows.
    ///
    /// Also returns roughly how many tokens the new edits free.
    pub(super) fn build(
        &mut self,
        settings: &Settings,
        over_limit: Option<u64>,
        prefix_changes: bool,
        keep: Option<&BTreeSet<lanes::PartKey>>,
    ) -> (Option<View>, u64) {
        self.build_for(
            settings,
            over_limit.map(RefusalBasis::Total),
            prefix_changes,
            keep,
            false,
        )
    }

    /// A `ctx_keep` leaves the queue only after a pass with a call boundary
    /// has built a view or found nothing to remove.
    pub(super) fn take_landed_keep(
        &mut self,
    ) -> (Option<BTreeSet<lanes::PartKey>>, Option<KeepWait>) {
        let keep = self.next_keep.take();
        if let Some(kept) = &keep {
            self.kept_parts.clone_from(kept);
            self.prune_kept_parts();
        }
        let after = if keep.is_some() && self.pending_keep == keep {
            self.pending_keep = None;
            self.handled_keep_call = KeepCall::latest(&self.index);
            self.pending_keep_after = None;
            // A refused view retries at the call it actually used, not the
            // earlier call it was waiting behind.
            self.handled_keep_call.clone().map(KeepWait::Indexed)
        } else {
            None
        };
        (keep, after)
    }

    pub(super) fn build_for(
        &mut self,
        settings: &Settings,
        over_limit: Option<RefusalBasis>,
        prefix_changes: bool,
        keep: Option<&BTreeSet<lanes::PartKey>>,
        flush: bool,
    ) -> (Option<View>, u64) {
        crate::build_timing::begin(&self.key);
        let (view, freed) = self.build_as(
            settings,
            over_limit,
            prefix_changes,
            keep,
            flush,
            BuildCause::Ordinary,
        );
        crate::build_timing::built("notice", view.as_ref());
        (view, freed)
    }

    /// A personal wrap-up's release uses the same builder and hold as a
    /// flush. If the flush cannot land, the summaries remain eligible for
    /// the next independently permitted view.
    pub(crate) async fn offer_released_wrapup<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
    ) {
        self.release_paused_wrapup_for_pressure(settings);
        if !self.take_wrapup_flush() || self.flush_reason(settings).is_some() {
            return;
        }
        let before = self.command_snapshot();
        crate::build_timing::begin(&self.key);
        let (view, _) = self.build_as(settings, None, false, None, true, BuildCause::WrapupRelease);
        crate::build_timing::built("notice", view.as_ref());
        let mut host_refusal = None;
        if let Some(view) = view {
            self.app_cause = "explicit_flush".into();
            let (delivered, _, refusal) = self.publish_recorded(client, view).await;
            if delivered {
                return;
            }
            host_refusal = refusal;
        }
        // A refused flush doesn't keep the edits it tried, or ask again for
        // the same history. A later permitted view can still carry it.
        let version = self.version;
        self.install_command_snapshot(before);
        if let Some(refusal) = &host_refusal {
            self.take_host_refusal(refusal);
        }
        self.version = self.version.max(version);
    }

    fn build_as(
        &mut self,
        settings: &Settings,
        over_limit: Option<RefusalBasis>,
        prefix_changes: bool,
        keep: Option<&BTreeSet<lanes::PartKey>>,
        flush: bool,
        cause: BuildCause<'_>,
    ) -> (Option<View>, u64) {
        self.next_pressure_pass = None;
        if !self.management.managed() {
            return (None, 0);
        }
        // The recovery is saved before handover. Until the runner holds it,
        // another build must not spend the same immediate attempt again.
        if self.recovery_in_flight() {
            return (None, 0);
        }
        self.next_flush = flush;
        let _timing = crate::notice_cost_timing::span("build.total");
        // Before anything is built on summaries mc.db no longer has.
        // When the cut moves back past what the index holds, the transcript
        // is read again first and this build waits for it.
        self.reload_changed_summaries();
        if !self.index_ready {
            return (None, 0);
        }
        if self.latest_unknown {
            tracing::info!(
                session = %self.key.session,
                "ck-mc: session: no view until the runner's applied view is read back"
            );
            return (None, 0);
        }
        // A moved session whose summaries stop short of its move floor can
        // build no view the runner may take: each would cut where the
        // summaries end, before the floor. A `ctx_keep` this pass carried
        // waits for a view that can land it.
        if self.short_of_host_floor() {
            return (None, 0);
        }
        if self.short_of_move_floor() {
            self.hold_below_move_floor("a cut where the summaries end");
            return (None, 0);
        }
        // The same for history the runner serves without part numbers: the
        // summary through it is due, and views wait for it. A session
        // without a summarizer whose view was refused for it waits for the
        // next Setup.
        if self.short_of_numbers_floor() || self.numbers_views_held {
            if !self.numbers_views_held {
                self.hold_below_numbers_floor("a cut where the summaries end");
            }
            return (None, 0);
        }
        let mut visible = self.wrapup_visible_summaries();
        if visible < self.summaries.len()
            && (prefix_changes
                || over_limit.is_some()
                // A summary can finish while a refused request waits for a
                // view, even before a reading requires emergency cleanup.
                || self.refused_request_over()
                || matches!(cause, BuildCause::Ride(Some(_)))
                // The runner can't serve its old view after this history change.
                || self.numbers_view_due()
                || pass::in_force_band(&self.pressure(), settings)
                || (flush && !matches!(cause, BuildCause::WrapupRelease)))
        {
            visible = self.summaries.len();
        }
        // A flush usually refreshes the delta. A first baseline with
        // something to show needs a full rebuild instead.
        let flush = flush && !self.flush_makes_first_baseline(settings);
        self.next_flush = flush;
        self.next_keep = keep.cloned();
        self.retire_banned_queued();
        self.app_cause = if over_limit.is_some() {
            "over_limit"
        } else if prefix_changes {
            "cache_lost"
        } else if self.head_stale {
            "history_changed"
        } else if self.summary_on_its_way(settings)
            || self.summaries.last().is_some_and(|s| {
                self.baseline
                    .as_ref()
                    .is_none_or(|b| s.sequence > b.through_sequence)
            })
        {
            "history_refresh"
        } else {
            "execute"
        }
        .into();
        // A flush without a baseline keeps the head as shown; there was no
        // render to bracket or database input to check a second time.
        let renders_head = self.features.summarizer && (!flush || self.baseline.is_some());
        let (mut history, cut) = self.history_ops_through(settings, flush, visible);
        if renders_head && !self.check_move_after_head() {
            return (None, 0);
        }
        let latched = self.emergency_latched;
        let (sealed, freed) =
            self.build_lanes(settings, over_limit, prefix_changes, &history, cut, cause);
        match sealed {
            Sealed::Done(view) => (view, freed),
            Sealed::Unchanged => {
                // With nothing to change, there is nothing for the runner to
                // refuse. The current request still carried these results.
                self.commit_bookmark();
                (None, 0)
            }
            Sealed::RetryWithoutCut => {
                // A cut affects lane eligibility and how much the emergency
                // lane still needs to free. Re-plan before sealing again.
                self.emergency_latched = latched;
                history.retain(|op| !matches!(op, EditOp::Cut { .. }));
                if let Some(previous) = self
                    .latest
                    .iter()
                    .flat_map(|view| &view.edits)
                    .find(|edit| matches!(edit.op, EditOp::Cut { .. }))
                {
                    history.push(previous.op.clone());
                }
                let (sealed, freed) =
                    self.build_lanes(settings, over_limit, prefix_changes, &history, None, cause);
                match sealed {
                    Sealed::Done(view) => (view, freed),
                    Sealed::Unchanged => {
                        // The failed cut was work this pass could not land.
                        self.next_pressure_pass = None;
                        (None, 0)
                    }
                    Sealed::RetryWithoutCut => unreachable!("the retry proposes no new cut"),
                }
            }
        }
    }

    fn build_lanes(
        &mut self,
        settings: &Settings,
        over_limit: Option<RefusalBasis>,
        prefix_changes: bool,
        history: &[EditOp],
        cut: Option<u64>,
        cause: BuildCause<'_>,
    ) -> (Sealed, u64) {
        let media_ride = match cause {
            BuildCause::Ordinary | BuildCause::WrapupRelease => None,
            BuildCause::Ride(over) => over,
        };
        let keep = self.next_keep.as_ref().or(self.pending_keep.as_ref());
        let flush = self.next_flush;
        let lanes_timing = crate::build_timing::stage("build.lanes");
        let edited = self.edited(cut);
        let (context, usable, cutoff) = Self::lane_context(
            &self.index,
            &edited,
            settings,
            &self.conditions,
            self.features.keep_first_message,
            self.signed_floor(),
        );
        // A part two lanes want keeps the first lane's shape, so the order
        // here decides it: the model's own request first, then the lanes
        // that keep a call, then the rest. A requested part in the protected
        // tail waits until it leaves the tail, as in the plugin
        // (`pendingDropVeto`).
        let mut wanted: Vec<(lanes::PartKey, lanes::Shape)> = self
            .queued
            .iter()
            .filter(|key| !lanes::in_protected_tail(&context, key, cutoff))
            .map(|key| (key.clone(), lanes::Shape::Requested))
            .collect();
        if let Some(kept) = self.next_keep.as_ref() {
            wanted.extend(lanes::keep_drops_with_notice_marks(
                &context,
                kept,
                cutoff,
                self.notice_keep,
            ));
        }
        let injected = lanes::injected_text(&context, cutoff);
        // Parts whose only edit is a stripped injection: caveman may compress
        // them on this pass, starting from the stripped text.
        let stripped_only: Vec<lanes::PartKey> = injected
            .iter()
            .map(|(key, _)| key.clone())
            .filter(|key| !wanted.iter().any(|(earlier, _)| earlier == key))
            .collect();
        wanted.extend(injected);
        wanted.extend(lanes::spent_control_plane(&context));
        let pressure_pass = !self.swept_this_stay
            && (over_limit.is_some() || pass::at_execute(&self.pressure(), settings));
        if pressure_pass {
            let kept = self.next_keep.as_ref().unwrap_or(&self.kept_parts);
            wanted.extend(
                lanes::pressure_sweep(&context, self.reclaim_bookmark, self.notice_keep, cutoff)
                    .into_iter()
                    .filter(|(key, _)| !kept.contains(key)),
            );
        }
        wanted.extend(self.age_reasoning_drops(&context, settings.keep_reasoning_tokens));
        wanted.retain(|(key, shape)| {
            *shape == lanes::Shape::Requested || !self.failed_parts.contains(key)
        });
        // On a `ctx_keep` pass the parts the model chose stay whole: the
        // other lanes still land, but none of them takes a kept part.
        let kept = |key: &lanes::PartKey| keep.is_some_and(|kept| kept.contains(key));
        wanted.retain(|(key, _)| !kept(key));
        let (mut ops, mut covered) = lanes::drop_ops(&context, &wanted);
        // Another rewrite on this pass: a lane edit, a history head or cut
        // that changes, or a ride whose request's prefix changes anyway.
        let head_changes = history.iter().any(|op| {
            !self
                .latest
                .as_ref()
                .is_some_and(|view| view.edits.iter().any(|edit| edit.op == *op))
        });
        let priced = !ops.is_empty() || head_changes || prefix_changes;
        self.next_latch = false;
        if self.emergency_drop_allowed(settings, over_limit.is_some(), priced) {
            let queued_for_emergency: Vec<_> = wanted
                .iter()
                .filter(|(_, shape)| *shape == lanes::Shape::Requested)
                .cloned()
                .collect();
            let (queued_ops, queued_covered) = lanes::drop_ops(&context, &queued_for_emergency);
            let (request_tokens, known_request) = match over_limit {
                Some(RefusalBasis::Own {
                    count,
                    surface_tokens,
                }) => {
                    // Reprice queued drops and a moved cut in the same units as
                    // the original estimate. This also keeps any replacement
                    // head in fixed cost, not in the reclaimable transcript.
                    let rendered = self.rendered_view(self.latest.as_ref());
                    let previous = rendered.iter().flat_map(|v| &v.edits).map(|e| &e.op);
                    let projected = self
                        .emergency_replay(previous, history, &queued_ops)
                        .map_or(count, |(_, ops)| {
                            self.size_served_request(ops, surface_tokens)
                        });
                    (None, Some(projected))
                }
                Some(RefusalBasis::Total(tokens)) => (Some(tokens), None),
                None => (None, None),
            };
            let prompt_tokens = self.pressure().last_prompt_tokens.unwrap_or(0);
            let removed_tokens = if known_request.is_some() {
                0
            } else if over_limit.is_some() {
                self.emergency_removed_tokens(history, &queued_ops)
            } else {
                let newer_from = lanes::first_after_reading(&self.index, prompt_tokens);
                self.emergency_removed_before(history, &queued_ops, newer_from)
            };
            let emergency = lanes::Emergency {
                prompt_tokens,
                request_tokens,
                notes: self.notes.clone(),
                ceiling_tokens: (usable as f64 * settings.execute_threshold_percentage / 100.0)
                    as u64,
                usable_tokens: usable,
                over_limit: over_limit.is_some(),
                priced,
                removed_tokens,
            };
            let emergency_edited = edited.including(&queued_covered);
            let emergency_context = lanes::Context {
                edited: &emergency_edited,
                ..context
            };
            let selected = lanes::emergency_drop_excluding(
                &emergency_context,
                cutoff,
                &emergency,
                known_request,
                |entry, part| {
                    if self.failed_parts.is_empty() && keep.is_none() {
                        return false;
                    }
                    let key = (entry.mid.clone(), part.id.clone());
                    self.failed_parts.contains(&key) || kept(&key)
                },
            );
            if !selected.is_empty() {
                // An over-limit request drops calls whole, whatever shape an
                // earlier lane asked for.
                if over_limit.is_some() {
                    let whole: BTreeSet<&lanes::PartKey> =
                        selected.iter().map(|(key, _)| key).collect();
                    wanted.retain(|(key, _)| !whole.contains(key));
                }
                wanted.extend(selected);
                (ops, covered) = lanes::drop_ops(&context, &wanted);
                // The batch counts once the runner takes the view.
                self.next_latch = true;
            }
        }
        // A replacement result must survive the edits already chosen for this
        // pass, including the pressure sweep and any emergency batch.
        let cleanup_edited = edited.including(&self.renderable_covered(&ops, &covered));
        let cleanup_context = lanes::Context {
            edited: &cleanup_edited,
            ..context
        };
        let replacements = lanes::lookup_replacements(&cleanup_context, cutoff);
        let mut cleanup = lanes::superseded_edits(&cleanup_context, self.reclaim_bookmark);
        cleanup.extend(
            replacements
                .iter()
                .map(|(old, _)| (old.clone(), lanes::Shape::Whole)),
        );
        cleanup.retain(|(key, _)| !kept(key) && !self.failed_parts.contains(key));
        let (cleanup_ops, cleanup_covered) = if cleanup.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            lanes::drop_ops(&cleanup_context, &cleanup)
        };
        let preserve_replacements: BTreeSet<_> = {
            let dropped: BTreeSet<_> = cleanup_covered.iter().collect();
            replacements
                .iter()
                .filter(|(old, _)| dropped.contains(old))
                .map(|(_, replacement)| replacement)
                .collect()
        };
        ops.extend(cleanup_ops);
        covered.extend(cleanup_covered);
        // Answered images go once content at least as new has been dropped,
        // by an earlier view or by this pass.
        // Parts set aside after a view failed ck-mc's own checks stay out of
        // every automatic lane, so the failure doesn't repeat each pass.
        let image_skip: Vec<lanes::PartKey> = covered
            .iter()
            .chain(keep.into_iter().flatten())
            .chain(self.failed_parts.iter())
            .cloned()
            .collect();
        let images = lanes::Images {
            outputs: &self.image_outputs,
            watermark: edited
                .watermark(&self.index)
                .max(lanes::ops_watermark(&self.index, &ops)),
            cutoff,
            over_limit: over_limit.is_some(),
            skip: &image_skip,
        };
        let mut media = if lanes::media::can_plan(self.conditions.rules.media.as_ref(), media_ride)
        {
            let served = self.rendered_view(self.latest.as_ref());
            lanes::media::plan(
                &context,
                &images,
                self.conditions.rules.media.as_ref(),
                media_ride,
                served
                    .iter()
                    .flat_map(|view| &view.edits)
                    .map(|edit| &edit.op),
                ops.iter()
                    .filter(|op| !self.render_failed.excludes(op))
                    .chain(history),
                |entry, part| {
                    self.render_failed
                        .excludes_replacement(&entry.mid, &part.id)
                },
            )
        } else {
            lanes::media::Plan::default()
        };
        if let Some(over) = media_ride.filter(|_| media.ops.is_empty()) {
            let served = self.rendered_view(self.latest.as_ref());
            tracing::warn!(
                session = %self.key.session,
                media_over = ?over,
                media = %lanes::media::why_kept(
                    &context,
                    &images,
                    served
                        .iter()
                        .flat_map(|view| &view.edits)
                        .map(|edit| &edit.op),
                ),
                "ck-mc: session: found no media to remove for a request with too many"
            );
            if over_limit.is_none() && !prefix_changes {
                return (Sealed::Done(None), 0);
            }
        }
        let (image_ops, image_parts) = if media.parts.is_empty() {
            lanes::answered_images(&context, &images)
        } else {
            let skip: Vec<_> = image_skip.iter().chain(&media.parts).cloned().collect();
            lanes::answered_images(
                &context,
                &lanes::Images {
                    skip: &skip,
                    ..images
                },
            )
        };
        ops.append(&mut media.ops);
        covered.extend(media.parts.iter().cloned());
        let caveman_skip: Vec<lanes::PartKey> = covered
            .iter()
            .filter(|key| !stripped_only.contains(key))
            .cloned()
            .chain(keep.into_iter().flatten().cloned())
            .chain(self.failed_parts.iter().cloned())
            .collect();
        ops.extend(image_ops);
        covered.extend(image_parts);
        // Caveman text replaces any other text edit of the same part this
        // pass made (a stripped injection): it starts from the stripped text.
        self.next_caveman = None;
        if let (true, Some(caveman)) = (self.features.caveman, settings.caveman.as_ref()) {
            let (texts, next) =
                lanes::caveman(&context, caveman, &self.caveman, cutoff, &caveman_skip);
            for ((mid, part_id), text) in texts {
                let Some((_, part)) = self.index.find(&mid, &part_id) else {
                    continue;
                };
                ops.retain(|op| {
                    !matches!(op, EditOp::Replace { mid: m, part: p, field, .. }
                        if *m == mid && *p == part_id && field == "text")
                });
                ops.push(EditOp::Replace {
                    mid,
                    part: part_id,
                    field: "text".into(),
                    value: serde_json::json!(text),
                    expect: part.digest.clone(),
                });
            }
            self.next_caveman = Some(next);
        }
        let renderable_covered = self.renderable_covered(&ops, &covered);
        let pass_edited = edited.including(&renderable_covered);
        // A rewrite with no batch rearms the emergency lane, so outputs that
        // become droppable later can still form one (the plugin keeps the
        // episode armed on such a pass). A changed prefix loses the cache
        // whether or not a view follows; a lane edit or head change counts
        // once taken.
        self.next_rearm = false;
        if (priced || !ops.is_empty()) && !self.next_latch {
            if prefix_changes {
                self.emergency_latched = false;
            } else {
                self.next_rearm = true;
            }
        }
        let freed = freed_tokens(&context, &renderable_covered);
        let bookmark = pressure_pass.then(|| lanes::pressure_bookmark(&self.index));
        // The existing lanes have first pick, and a result they remove on
        // this pass cannot stand in for an older call.
        let ride_context = lanes::Context {
            edited: &pass_edited,
            ..context
        };
        let protected = |key: &lanes::PartKey| kept(key) || preserve_replacements.contains(key);
        // Superseded reads leave a later completed read of the same path,
        // which also stands in for any failed reads of that path.
        let mut ride_wanted = lanes::superseded_reads(&ride_context, cutoff);
        ride_wanted.extend(lanes::retried_failures(&ride_context, cutoff));
        ride_wanted.retain(|(key, _)| !protected(key) && !self.failed_parts.contains(key));
        let ride_parts: Vec<_> = if ride_wanted.is_empty() {
            Vec::new()
        } else {
            lanes::drop_ops(&ride_context, &ride_wanted)
                .0
                .into_iter()
                .filter_map(|op| {
                    if self.render_failed.excludes(&op) {
                        return None;
                    }
                    match op {
                        EditOp::Drop {
                            mid,
                            part: Some(part),
                        } => Some((mid, part)),
                        _ => None,
                    }
                })
                .collect()
        };
        // A pass whose lanes have no new edit publishes nothing. A memory
        // another writer saved changes only the history head's second
        // message: it waits for a pass that rewrites anyway, as the plugin's
        // history refresh rides a rewrite and never starts one.
        let shown;
        let history = if !flush
            && ops.is_empty()
            && !prefix_changes
            && over_limit.is_none()
            && self.next_keep.is_none()
            && !self.summary_unshown
            && !self.head_stale
            && self.only_m1_changes(history)
        {
            shown = self.head_as_shown(
                "only memories in m[1] changed; they wait for a pass that rewrites anyway",
            );
            &shown
        } else {
            history
        };
        ops.extend(history.iter().cloned());
        drop(lanes_timing);
        let riders = view_builder::RideDrops {
            parts: &ride_parts,
            prefix_changes,
        };
        let sealed = self.seal_candidate(ops, &covered, true, false, riders);
        if let Sealed::Done(Some(_)) = &sealed {
            media.log(
                &self.key.session,
                matches!(cause, BuildCause::Ride(_)),
                |key| self.next_covered.contains(key),
            );
        }
        let freed = if matches!(sealed, Sealed::Done(Some(_))) {
            let ride_freed = ride_parts
                .iter()
                .filter(|key| self.next_covered.contains(key))
                .filter_map(|(mid, part)| self.index.find(mid, part))
                .map(|(_, part)| crate::tokens::part(part))
                .sum::<u64>();
            freed + ride_freed
        } else {
            0
        };
        if let Some(bookmark) =
            bookmark.filter(|_| matches!(sealed, Sealed::Done(Some(_)) | Sealed::Unchanged))
        {
            self.next_pressure_pass = Some(PressurePass {
                bookmark,
                keep_due: self.keep_due_after_pass(settings, usable, freed),
            });
        }
        (sealed, freed)
    }

    /// Commands and rebuilds use the same tail boundary, so queued work is
    /// reported as ready only after it leaves the recent protected tail.
    pub(super) fn lane_context<'a>(
        index: &'a Index,
        edited: &'a lanes::Edited,
        settings: &'a Settings,
        conditions: &Conditions,
        keep_first_message: bool,
        signed_floor: Option<u64>,
    ) -> (lanes::Context<'a>, u64, Option<u64>) {
        let context = lanes::Context {
            index,
            edited,
            protected_tools: &settings.protected_tools,
            keep_first_message,
            signed_floor,
        };
        let usable = pass::usable_window(conditions);
        let floor = settings
            .protected_tokens
            .unwrap_or_else(|| lanes::default_protected_tokens(usable));
        let cutoff = lanes::protected_cutoff(&context, floor);
        (context, usable, cutoff)
    }

    fn reasoning_is_bound(&self) -> bool {
        self.conditions.rules.signed_parts != SignedParts::None
    }

    pub(super) fn age_reasoning_drops(
        &self,
        context: &lanes::Context<'_>,
        budget: u64,
    ) -> Vec<(lanes::PartKey, lanes::Shape)> {
        // Signed reasoning allows omitting an oldest run, but any kept bound
        // encrypted part requires the earlier request unchanged. Even an
        // oldest-run age drop from that prefix invalidates it.
        if self.reasoning_is_bound() && self.keeps_encrypted_part(context.signed_floor) {
            return Vec::new();
        }
        let model = &self.conditions.model;
        let anthropic = model.provider.contains("anthropic") || model.model.contains("claude");
        lanes::reasoning_over_budget(context, budget, anthropic)
    }

    fn keeps_encrypted_part(&self, signed_floor: Option<u64>) -> bool {
        // A successor view carries or advances the accepted cut, so parts
        // at or before it leaves with the same view as any age drops.
        let mut encrypted = self
            .index
            .entries()
            .iter()
            .filter(|entry| self.cut.is_none_or(|cut| entry.ordinal > cut))
            .flat_map(|entry| {
                crate::neutral::carried_parts(entry)
                    .filter(move |part| {
                        part.seal == Seal::Encrypted
                            && !lanes::stripped_by_floor(signed_floor, entry, part)
                    })
                    .map(move |part| (entry, part))
            })
            .peekable();
        if encrypted.peek().is_none() {
            return false;
        }
        let Some(edited) = self.confirmed_thinking_edits() else {
            return true;
        };
        encrypted.any(|(entry, part)| !edited.covers(&entry.mid, &part.id))
    }

    /// Turn a pass's edits into the next view, and forget the queued drops
    /// it covers.
    pub(super) fn seal(&mut self, ops: Vec<EditOp>, covered: &[lanes::PartKey]) -> Option<View> {
        let remaining = ops
            .iter()
            .filter(|op| !matches!(op, EditOp::Cut { .. }))
            .cloned()
            .collect();
        let riders = view_builder::RideDrops::default();
        match self.seal_candidate(ops, covered, true, false, riders) {
            Sealed::Done(view) => view,
            Sealed::Unchanged => None,
            Sealed::RetryWithoutCut => {
                match self.seal_candidate(remaining, covered, false, true, riders) {
                    Sealed::Done(view) => view,
                    Sealed::Unchanged => None,
                    Sealed::RetryWithoutCut => unreachable!("the retry proposes no new cut"),
                }
            }
        }
    }

    fn seal_candidate(
        &mut self,
        mut ops: Vec<EditOp>,
        covered: &[lanes::PartKey],
        retry_cut: bool,
        keep_old_cut: bool,
        riders: view_builder::RideDrops<'_>,
    ) -> Sealed {
        if self.recovery_in_flight() {
            return Sealed::Done(None);
        }
        let _timing = crate::build_timing::stage("build.seal");
        let version = self.version + 1;
        ops.retain(|op| !self.render_failed.excludes(op));
        let mut covered = self.renderable_covered(&ops, covered);
        let is_cut = |op: &EditOp| matches!(op, EditOp::Cut { .. });
        let has_new_cut = retry_cut
            && ops.iter().any(|op| {
                is_cut(op)
                    && !self
                        .latest
                        .iter()
                        .flat_map(|view| &view.edits)
                        .any(|e| e.op == *op)
            });
        let built = {
            let retire = retired_history(self.summaries.is_empty(), &ops);
            let full = self.with_replaced_outputs(&ops);
            view_builder::next_view_with_riders(
                self.latest.as_ref(),
                full.as_deref().unwrap_or(self.index.entries()),
                ops,
                view_builder::ViewPolicy {
                    rules: &self.conditions.rules,
                    version,
                    built_through: self
                        .index
                        .cursor()
                        .filter(|_| self.view_anchor)
                        .map(|cursor| cursor.mid.clone()),
                    new_signed: (self.view_anchor && self.reasoning_is_bound())
                        .then(|| "strip".into()),
                    signed_floor: self.signed_floor.clone(),
                    cut_anchor: self.index.cut_anchor(),
                    force: self.render_failed.repair_pending,
                },
                |op| {
                    (!(keep_old_cut && is_cut(op)) && retire(op)) || self.render_failed.excludes(op)
                },
                &mut self.view_validation,
                riders,
            )
        };
        Sealed::Done(match built {
            Ok(Some(view)) => {
                if self.repeats_failed_edits(&view) {
                    self.discard_held_view();
                    return Sealed::Done(None);
                }
                // Provider-rule companion drops of signed reasoning remain
                // allowed on an excluded message: without them, edits before
                // that reasoning would produce a request the provider refuses.
                if self.repeats_failed_reasoning_drop(&view) {
                    self.discard_held_view();
                    return Sealed::Done(None);
                }
                // A moved session's view must cut at or after its move floor
                // (see `move_floor`). One that doesn't stays here, and the
                // runner keeps serving the view it has.
                if let Some(why) = self.move_floor_breach(&view) {
                    self.discard_held_view();
                    self.hold_below_move_floor(&why);
                    return Sealed::Done(None);
                }
                self.release_move_floor_hold();
                // Nor may any view cut before history the runner serves
                // without part numbers (see `numbers_unknown`).
                if let Some(why) = self.numbers_floor_breach(&view) {
                    self.discard_held_view();
                    self.log_running_call_below_numbers_floor();
                    self.hold_below_numbers_floor(&why);
                    return Sealed::Done(None);
                }
                self.release_numbers_floor_hold();
                if !self.view_reaches_host_floor(&view) {
                    self.discard_held_view();
                    return Sealed::Done(None);
                }
                self.version = version;
                let dropped = view_builder::dropped_at(&view.edits, version);
                covered.extend(
                    riders
                        .parts
                        .iter()
                        .filter(|(mid, part)| dropped.contains(&(mid.as_str(), part.as_str())))
                        .cloned(),
                );
                self.next_covered = covered;
                Some(view)
            }
            // Nothing new to land: what the pass covered was covered already.
            // The head it rendered is the one shown, so a due fold is done:
            // left pending, it would rewrite `m[0]` on a later pass whose
            // cache is still warm.
            Ok(None) => {
                self.take_landed_keep();
                let flush = std::mem::take(&mut self.next_flush);
                self.forget_queued(&covered);
                if let Some(next) = self.next_baseline.take() {
                    self.baseline = Some(next);
                    if !flush {
                        self.fold_due = false;
                        self.head_stale = false;
                    }
                }
                if let Some(next) = self.next_caveman.take() {
                    self.caveman = next;
                }
                return Sealed::Unchanged;
            }
            Err(_) if has_new_cut => return Sealed::RetryWithoutCut,
            // A lane's bug. When the refusal names the part at fault, only that
            // part is set aside, and the next pass does the rest of the work.
            // When it names none, or one that was set aside before, all the
            // work is forgotten, queued drops and the parts automatic lanes
            // chose alike, so the same failure does not repeat on every pass.
            Err(refusal) => {
                self.next_pressure_pass = None;
                let at_fault =
                    refusal_part(&refusal).filter(|part| self.failed_parts.insert(part.clone()));
                if let Some(part) = at_fault {
                    self.forget_queued(&[part]);
                } else {
                    self.forget_queued(&covered);
                    self.failed_parts.extend(covered.iter().cloned());
                    self.failed_parts.extend(riders.parts.iter().cloned());
                }
                self.next_latch = false;
                self.next_rearm = false;
                tracing::warn!(
                    session = %self.key.session,
                    ?refusal,
                    "ck-mc: session: no valid view"
                );
                None
            }
        })
    }

    /// Tests only: the next view with `ops` added, without ck-mc's checks.
    /// For fixtures that need a view's effect on what ck-mc records, not its
    /// validity: the pinned app-read samples show a dropped part in the
    /// newest message, which [`Session::seal`] now refuses, and their bytes
    /// must not change.
    #[cfg(test)]
    pub(crate) fn seal_unchecked(&mut self, ops: Vec<EditOp>) -> View {
        let version = self.version + 1;
        self.version = version;
        let mut edits = self
            .latest
            .as_ref()
            .map(|view| view.edits.clone())
            .unwrap_or_default();
        edits.extend(
            ops.into_iter()
                .map(|op| cortexkit_role_compaction::view::Edit::new(version, op)),
        );
        View::seal(version, edits)
    }

    /// Whether `view` is over the size limit (compaction contract V5). Views name edits, never
    /// copies, so one this large is a bug in the code that built it. It is
    /// not sent, the runner keeps the view it has, and the queued drops it
    /// carried are forgotten, as for any view that fails ck-mc's own checks.
    pub(super) fn refuse_oversized(&mut self, view: &View) -> bool {
        let _timing = crate::build_timing::stage("publish.size_check");
        let size = self.view_validation.encoded_size(view);
        if size <= MAX_VIEW_BYTES {
            return false;
        }
        self.count_first_view();
        self.next_pressure_pass = None;
        self.next_baseline = None;
        self.next_caveman = None;
        self.next_latch = false;
        self.next_rearm = false;
        let covered = std::mem::take(&mut self.next_covered);
        self.forget_queued(&covered);
        // As after a view that fails ck-mc's own checks: its parts are set
        // aside, so the same oversized view isn't built again on every pass.
        self.failed_parts.extend(covered.iter().cloned());
        tracing::info!(
            session = %self.key.session,
            view_version = %view.version,
            bytes = %size,
            max_bytes = %MAX_VIEW_BYTES,
            "ck-mc: session: view not sent: view_too_large"
        );
        true
    }

    /// The cache-bust analyzer reads the view version, edit count and cut
    /// to tell which request first carried a rebuilt view. The cut field
    /// distinguishes `cut through <message id>` from `no cut`.
    pub(super) fn log_view_accepted(&self, view: &View, note: Option<&str>) {
        let cut = view
            .edits
            .iter()
            .find_map(|edit| match &edit.op {
                EditOp::Cut { through } => Some(format!("cut through {through}")),
                _ => None,
            })
            .unwrap_or_else(|| "no cut".to_string());
        let note = note.map(|note| format!("; {note}")).unwrap_or_default();
        tracing::info!(
            session = %self.key.session,
            view_version = %view.version,
            edit_count = %view.edits.len(),
            %cut,
            %note,
            "ck-mc: session: view accepted"
        );
    }
}
