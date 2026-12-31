//! The summarizer: when a run is due, the account wait, and what a finished
//! run publishes.

use super::*;
use crate::context_db::PublishFault;

#[derive(Clone, Debug)]
pub(super) struct PendingPublication {
    result: run::Summarized,
    recall: crate::context_db::Recall,
    error: String,
    previous_through: Option<u64>,
}

/// What a refused request counts as when it asks for a summary, as in the
/// plugin, whose recovery raises a refused request's usage to this.
const REFUSED_USAGE_PERCENTAGE: f64 = 95.0;

const PUBLICATION_BACKOFF_MS: [u64; 2] = [50, 150];

mod stretch_owner;

struct AutomaticPlan {
    quota: crate::summary::drain::Usage,
    force: bool,
    from: u64,
    until: u64,
    reason: trigger::Reason,
    prompt: Option<(u64, String)>,
    taken_mark: Option<(u64, String)>,
}

/// Why a run near the threshold was held back: it would take fewer tokens
/// out of the next request than such a run must.
struct TooLittle {
    /// What was weighed, as the log says it.
    what: &'static str,
    until: u64,
    gives_back: u64,
    least: u64,
}

fn automatic_range(
    protected_tail: u64,
    lift_floor: bool,
    pressure: &trigger::Pressure,
    bounded: impl Fn(u64, bool) -> u64,
    decide: &mut impl FnMut(u64, bool) -> Option<trigger::Reason>,
) -> (u64, Option<trigger::Reason>) {
    let lift = pressure.force || lift_floor;
    let mut until = bounded(protected_tail, lift);
    let mut reason = decide(until, lift);
    if reason.is_none() && pressure.force {
        // Too little to read in the force band: keep only half the tail,
        // or a quarter from 95%, as the plugin does.
        let scale = if pressure.usage >= 95.0 { 0.25 } else { 0.5 };
        until = bounded((protected_tail as f64 * scale) as u64, true);
        reason = decide(until, true);
    }
    (until, reason)
}

/// The first ordinal past what a run from `from` on reads when the drain
/// quota grants it fewer tokens than its range up to `until` holds. The run
/// still keeps the first message that is present, even if that message alone
/// is larger, and even when earlier ordinals are gone from the transcript.
fn funded_until(
    entries: &[cortexkit_role_compaction::read::Entry],
    from: u64,
    until: u64,
    granted: u64,
) -> u64 {
    let entries = &entries[entries.partition_point(|entry| entry.ordinal < from)..];
    let Some(first) = entries.first() else {
        return until;
    };
    trigger::cap_run(entries, entry_removed_tokens, first.ordinal, until, granted)
}

impl Session {
    /// Retain the unindexed evaluator as an oracle for differential and cost
    /// tests. Ordinary builds have no runtime switch for trigger evaluation.
    #[cfg(any(test, feature = "notice-cost-timing"))]
    pub fn use_legacy_summary_scan(&mut self, legacy: bool) {
        self.legacy_summary_scan = legacy;
    }

    fn legacy_summary_scan(&self) -> bool {
        #[cfg(any(test, feature = "notice-cost-timing"))]
        {
            self.legacy_summary_scan
        }
        #[cfg(not(any(test, feature = "notice-cost-timing")))]
        {
            false
        }
    }

    pub(crate) fn summary_way(&self) -> crate::personal::Way {
        self.way(crate::personal::Work::Summary)
    }

    /// Who does this work for the chat, if anybody may: after a way back to
    /// the old plugin, nobody does any for a person's chats of that app.
    pub(super) fn way(&self, work: crate::personal::Work) -> crate::personal::Way {
        self.personal_background.as_ref().map_or_else(
            || crate::personal::way(self.personal(), work),
            |background| background.way(self.personal(), &self.key.harness, work),
        )
    }

    /// A summarizer run to start now, if one is due: the session has a
    /// summarizer, none is running, and the history it may read is worth a
    /// run at this usage.
    pub(crate) fn summary_due(&mut self, settings: &Settings) -> Option<run::Request> {
        self.summary_due_after(settings, false)
    }

    /// [`Session::summary_due`]; `refused` says a request that did not fit
    /// asks, which counts as emergency usage for this decision whatever the
    /// last reading says.
    pub(super) fn summary_due_after(
        &mut self,
        settings: &Settings,
        refused: bool,
    ) -> Option<run::Request> {
        if !self.management.managed() || !self.summary_way().available() {
            return None;
        }
        let _timing = crate::notice_cost_timing::span("trigger.summary_due");
        if self.has_pending_publication() {
            return None;
        }
        if self.payer_blocks(crate::summary::account_wait::now_ms()) {
            // Only the person's wrap-up may reuse work behind a lost-answer gate.
            return self
                .wrapup_may_pass_lost_gate()
                .then(|| self.wrapup_summary_due(settings))
                .flatten();
        }
        // No view may cut before history the runner serves without part
        // numbers, so a summary through it comes before any other.
        if let Some(due) = self.numbers_summary_due(settings) {
            return due;
        }
        if self.wrapup_target.is_some() {
            return self.wrapup_summary_due(settings);
        }
        let AutomaticPlan {
            quota,
            force,
            from,
            mut until,
            reason,
            prompt,
            taken_mark,
        } = self.plan_automatic_summary(settings, false, refused)?;
        let usage = quota.percentage;
        let lift_floor = taken_mark.is_some();
        let Some(admitted) = self.account_wait_admits(usage) else {
            // The floor's lift is for the run after the wait.
            if lift_floor {
                self.floor_pending_for = taken_mark;
            }
            return None;
        };
        let requested: u64 = self
            .index
            .entries()
            .iter()
            .filter(|entry| entry.ordinal >= from && entry.ordinal < until)
            .map(entry_removed_tokens)
            .sum();
        let Some(reservation) = self.drain.reserve(&quota, requested) else {
            tracing::info!(
                session = %self.key.session,
                spent_tokens = %self.drain.spent,
                "ck-mc: session: summary skipped: drain budget spent"
            );
            return None;
        };
        // A partially funded run may read only as much history as the drain
        // granted.
        if reservation.tokens < requested {
            until = funded_until(self.index.entries(), from, until, reservation.tokens);
        }
        self.reservation = Some(reservation);
        self.note_account_run(admitted, usage);
        self.run_start = Some(RunStart {
            lift: lift_floor.then(|| SpentLift {
                mark: taken_mark,
                lifted_before: self.floor_lifted_for.clone(),
            }),
            emergency: usage >= 95.0,
            through: self.summarized_through(),
        });
        // The lift is spent only by a run that actually starts.
        if lift_floor {
            self.floor_lifted_for = prompt.map(|(_, mid)| mid);
        }
        let mut request = self.begin_summary(settings, from, until, force, false);
        request.floor_lift = self
            .run_start
            .as_ref()
            .and_then(|start| start.lift.clone())
            .map(Into::into);
        request.trigger = Some(match reason {
            trigger::Reason::Proactive => "proactive",
            trigger::Reason::CommitClusters => "commit_clusters",
            trigger::Reason::TailSize => "tail_size",
            trigger::Reason::Force => "force",
        });
        Some(request)
    }

    fn automatic_summary_quota(
        &self,
        settings: &Settings,
        refused: bool,
    ) -> (u64, crate::summary::drain::Usage) {
        let pressure = self.pressure();
        let window = pass::usable_window(&pressure);
        let mut percentage = pass::usage(&pressure).unwrap_or(0.0) * 100.0;
        if refused {
            percentage = percentage.max(REFUSED_USAGE_PERCENTAGE);
        }
        let threshold = settings.execute_threshold_percentage;
        let quota = crate::summary::drain::Usage {
            now: self.clock(),
            percentage,
            threshold,
            force: refused || pass::in_force_band(&pressure, settings),
            usable: ((window as f64 * threshold / 100.0).round() as u64).max(1),
            per_run_cap: trigger::per_run_cap(window, threshold, percentage),
        };
        (window, quota)
    }

    pub(super) fn floor_lift_ready(&self, settings: &Settings) -> bool {
        if self.floor_pending_for.is_none()
            || self.floor_lift_short
            || self.has_pending_publication()
            || self.summaries_wait_for_account()
        {
            return false;
        }
        let (_, quota) = self.automatic_summary_quota(settings, false);
        quota.percentage >= quota.threshold
            && !self.drain.clone().exhausted(&quota)
            && !self.same_no_progress_history(quota.force)
    }

    /// Choose the same automatic range for an ordinary run and a stretch
    /// eligibility check. The latter only warms the transcript count caches.
    fn plan_automatic_summary(
        &mut self,
        settings: &Settings,
        probe: bool,
        refused: bool,
    ) -> Option<AutomaticPlan> {
        // Planning fills these caches while it reads the rest of the session,
        // so they leave the session until it ends.
        let mut due_window = std::mem::take(&mut self.due_window);
        let mut scan_counts = std::mem::take(&mut self.scan_counts);
        let plan =
            self.plan_with_caches(settings, probe, refused, &mut due_window, &mut scan_counts);
        self.due_window = due_window;
        self.scan_counts = scan_counts;
        plan
    }

    fn plan_with_caches(
        &mut self,
        settings: &Settings,
        probe: bool,
        refused: bool,
        due_window: &mut crate::summary::due::Window,
        scan_counts: &mut crate::summary::chunk::CountCache,
    ) -> Option<AutomaticPlan> {
        let (window, quota) = self.automatic_summary_quota(settings, refused);
        let threshold = quota.threshold;
        let usage = quota.percentage;
        let legacy = self.legacy_summary_scan();
        let cached = !legacy && self.features.summarizer && !self.summarizing;
        let from = self.summarized_through().map_or(1, |ordinal| ordinal + 1);
        let model = &self.conditions.model;
        let counter =
            crate::count::Counter::for_model(Some(&format!("{}/{}", model.provider, model.model)));
        if cached {
            let (identity, changed) = self.index.summary_changes();
            due_window.sync(
                self.index.entries(),
                identity,
                changed,
                from,
                counter,
                scan_counts,
            );
        }
        let prompt = if !cached {
            self.index
                .entries()
                .iter()
                .rev()
                .find(|entry| trigger::is_meaningful_user(entry))
        } else {
            due_window.prompt(self.index.entries())
        }
        .map(|entry| (entry.ordinal, entry.mid.clone()));
        // A stale reading says nothing about usage, so it doesn't clear the
        // mark: the mark waits for a reading under the current view. A late
        // statement brought no reading, so its pass leaves the mark too.
        let reading_new = !self.reading_stale && !self.statement_late;
        let clear_floor = (usage < threshold && reading_new)
            || self
                .floor_pending_for
                .as_ref()
                .is_some_and(|mark| Some(mark) != prompt.as_ref());
        if clear_floor && !probe {
            self.floor_pending_for = None;
        }
        if !self.features.summarizer || self.summarizing {
            return None;
        }
        let force = quota.force;
        let tail = trigger::protected_tail_tokens(window, threshold, usage);
        let entries = self.index.entries();
        let budget = trigger::trigger_budget(window, threshold);
        let cap = quota.per_run_cap;
        // At or over the threshold, a pass that starts no summary logs why, so
        // a session that stays over the threshold without summarizing can be
        // explained from the log.
        let at_threshold = usage >= threshold;
        let session = self.key.session.clone();
        let held = |why: std::fmt::Arguments<'_>| {
            if at_threshold {
                tracing::info!(
                    %session,
                    usage_pct = %format_args!("{:.0}", usage),
                    threshold_pct = %format_args!("{:.0}", threshold),
                    reason = %why,
                    "ck-mc: session: no summary started"
                );
            }
        };
        let exhausted = if probe {
            self.drain.clone().exhausted(&quota)
        } else {
            self.drain.exhausted(&quota)
        };
        if exhausted {
            held(format_args!(
                "the drain quota is spent ({} tokens this window)",
                self.drain.spent
            ));
            return None;
        }
        // A lift blocked by the same-history wait is still for the next run.
        // Do not take it just to find out whether there is a readable range.
        let no_progress_reason = "the last run made no progress; waiting for new history";
        if reading_new
            && !clear_floor
            && self.floor_pending_for.is_some()
            && self.same_no_progress_history(force)
        {
            held(format_args!("{no_progress_reason}"));
            return None;
        }
        // The trigger uses the session model; a routed summarizer gets its own
        // counter when the run starts. Only estimated counts need scaling.
        let calibration = counter.calibration();
        let ratio = calibration
            .prose_ratio
            .max(calibration.tools_ratio)
            .max(1.0);
        let scan_lines = (trigger::scan_budget(budget) as f64 / ratio).floor() as u64;
        let scaled_tail = (tail as f64 * if usage >= 95.0 { 0.25 } else { 0.5 }) as u64;
        let cached_bounds = (!legacy).then(|| {
            [(tail, false), (tail, true), (scaled_tail, true)].map(|(tokens, lift)| {
                let bounded = |cap| due_window.bounded(entries, from, tokens, lift, cap);
                (tokens, lift, bounded(cap), bounded(u64::MAX))
            })
        });
        // Where one run's range ends, and where the history waiting for a
        // summary does: the same place unless the per-run cap is in between.
        let bounds = |tail_tokens: u64, lift: bool| {
            if let Some(bounds) = &cached_bounds {
                let (_, _, capped, waiting) = bounds
                    .iter()
                    .find(|(tokens, lifted, ..)| *tokens == tail_tokens && *lifted == lift)
                    .expect("a protected-tail variant");
                return (*capped, *waiting);
            }
            let waiting = trigger::tail_start(entries, entry_tokens, from, tail_tokens, lift);
            let capped = trigger::cap_run(entries, entry_removed_tokens, from, waiting, cap);
            (capped, waiting)
        };
        let bounded = |tail_tokens: u64, lift: bool| bounds(tail_tokens, lift).0;
        // Consume the mark before inspecting the lifted head. A head that has
        // shrunk cannot re-arm the same mark on this evaluation. A pass after
        // a stale reading leaves the mark for the next current one, since
        // lifting the floor is for a pass at the threshold.
        let taken_mark = if reading_new && probe {
            (!clear_floor)
                .then(|| self.floor_pending_for.clone())
                .flatten()
        } else if reading_new {
            self.floor_lift_short = false;
            self.floor_pending_for.take()
        } else {
            None
        };
        let lift_floor = taken_mark.is_some();
        // After a refusal the ride has already dropped what it could, and the
        // last reading allows no other rebuild, so no drops are still to land.
        let after_drops = (force && !refused)
            .then(|| self.usage_after_drops(settings, usage))
            .flatten();
        let mut scan_at = |until: u64| -> Option<trigger::Scan> {
            if !legacy {
                let mut scan =
                    due_window.scan(entries, from, until, scan_lines, counter, scan_counts)?;
                scan.tokens = (scan.tokens as f64 * ratio).ceil() as u64;
                return Some(scan);
            }
            let low = entries.partition_point(|entry| entry.ordinal < from);
            let high = entries.partition_point(|entry| entry.ordinal < until);
            let readable = &entries[low..high.max(low)];
            let chunk = scan_counts.build(readable, scan_lines, counter)?;
            Some(trigger::Scan {
                tokens: (chunk.token_estimate as f64 * ratio).ceil() as u64,
                has_more: chunk.has_more,
                commit_clusters: chunk.commit_clusters,
                messages: chunk.messages,
                raw_tokens: readable.iter().map(entry_tokens).sum(),
                removed_tokens: readable.iter().map(entry_removed_tokens).sum(),
            })
        };
        let pressure = trigger::Pressure {
            usage,
            threshold,
            force,
            usable_window: window,
            // Drops land only on a pass allowed to rebuild. A head whose
            // summary is still to come is allowed one in the force band, so
            // the usage after its drops counts there.
            after_drops,
        };
        let views_need_summary = self.short_of_move_floor();
        let too_little = std::cell::Cell::new(None);
        let gives_back = |until: u64, lift: bool, scan: &trigger::Scan, least: u64| {
            too_little.set(None);
            // While the summaries of a moved or imported chat stop short of
            // its move floor, the runner can take no view at all, so nothing
            // but the next summary can relieve the chat, however little it
            // gives back.
            if views_need_summary {
                return true;
            }
            let weigh = |what, until| {
                let gives_back = self.served_tokens_in(from, until, least);
                (gives_back < least).then_some(TooLittle {
                    what,
                    until,
                    gives_back,
                    least,
                })
            };
            // All the waiting history counts, not only what one run's cap
            // lets it read. New messages arrive behind a full cap, so a start
            // that was mostly dropped would never grow to enough; the runs
            // must pass it to reach the rest.
            let mut short = weigh("the range", bounds(tail, lift).1);
            if short.is_none() {
                // What is left of the drain quota is different: the quota
                // comes back by itself, so a run it would cut down to a few
                // messages waits for that.
                let granted = self.drain.would_grant(&quota, scan.removed_tokens);
                if granted < scan.removed_tokens.min(cap) {
                    short = weigh(
                        "the part of the range the drain quota still covers",
                        funded_until(entries, from, until, granted),
                    );
                }
            }
            let enough = short.is_none();
            too_little.set(short);
            enough
        };
        let mut decide = |until: u64, lift: bool| {
            trigger::decide(
                &pressure,
                scan_at(until).as_ref(),
                budget,
                settings.commit_clusters,
                |scan, least| gives_back(until, lift, scan, least),
            )
        };
        let (until, decision) = automatic_range(tail, lift_floor, &pressure, bounded, &mut decide);
        if decision.is_none() {
            let prompt_ordinal = prompt.as_ref().map(|(ordinal, _)| *ordinal);
            // At the threshold, a long turn's history after the person's
            // newest prompt cannot be summarized while that prompt stays raw.
            // Mark only when lifting that floor exposes a meaningful head;
            // the next notice may lift it once, while queued work waits for it.
            if !probe
                && !force
                && !lift_floor
                && usage >= threshold
                && prompt.is_some()
                && prompt.as_ref().map(|(_, mid)| mid) != self.floor_lifted_for.as_ref()
            {
                let lifted = bounded(tail, true);
                if lifted > until && decide(lifted, true).is_some() {
                    self.floor_pending_for = prompt;
                    self.floor_lift_short = false;
                }
            }
            if let Some(short) = too_little.take() {
                // The lift still waits for the range to give back enough, but
                // it is not on its way: queued work may land meanwhile.
                if lift_floor && !probe {
                    self.floor_pending_for = taken_mark;
                    self.floor_lift_short = true;
                }
                held(format_args!(
                    "{} gives back {} tokens, below {}: messages {from}..{}, protected tail {tail} tokens, prompt {prompt_ordinal:?}",
                    short.what, short.gives_back, short.least, short.until
                ));
                return None;
            }
            let lifted = bounded(tail, true);
            let weights: Vec<(u64, u64)> = entries
                .iter()
                .filter(|entry| entry.ordinal >= from)
                .take(4)
                .map(|entry| (entry.ordinal, entry_tokens(entry)))
                .collect();
            held(format_args!(
                "nothing to summarize: messages {from}..{until} (unfloored {lifted}), protected tail {tail} tokens, per-run cap {cap}, trigger budget {budget}, after drops {after_drops:?}, floor mark {}, prompt {:?}, first weights {weights:?}",
                self.floor_pending_for.is_some(),
                prompt_ordinal
            ));
            return None;
        }
        let waits_for_history = if probe {
            self.same_no_progress_history(force)
        } else {
            self.waits_for_new_history(force)
        };
        if waits_for_history {
            held(format_args!("{no_progress_reason}"));
            return None;
        }
        Some(AutomaticPlan {
            quota,
            force,
            from,
            until,
            reason: decision?,
            prompt,
            taken_mark,
        })
    }

    /// Manual and automatic summaries share their request, routing and publication path.
    pub(super) fn begin_summary(
        &mut self,
        settings: &Settings,
        from: u64,
        until: u64,
        emergency: bool,
        force_keep_last_compartment: bool,
    ) -> run::Request {
        self.summary_started();
        self.run_in_flight(
            settings,
            from,
            until,
            emergency,
            force_keep_last_compartment,
        )
    }

    /// Mark the session's summary run as in flight, so no other run starts
    /// beside it, and build its request.
    fn run_in_flight(
        &mut self,
        settings: &Settings,
        from: u64,
        until: u64,
        emergency: bool,
        force_keep_last_compartment: bool,
    ) -> run::Request {
        let requested: u64 = self
            .index
            .entries()
            .iter()
            .filter(|entry| entry.ordinal >= from && entry.ordinal < until)
            .map(entry_removed_tokens)
            .sum();
        self.summarizing = true;
        tracing::info!(
            session = %self.key.session,
            first_ordinal = %from,
            last_ordinal = %until,
            requested_tokens = %requested,
            "ck-mc: session: summary started over a message range"
        );
        self.summary_request(
            settings,
            from,
            until,
            emergency,
            force_keep_last_compartment,
        )
    }

    /// What starting a summary run changes in the chat's summary state: the
    /// run is the retry of any account wait the chat met, and it is not a
    /// wrap-up's run unless its caller says so; the wrap-up's next retry
    /// waits for its end. A followed run makes these changes when it ends
    /// with its answer or a stop, not when it starts
    /// ([`Self::summary_finished`]).
    fn summary_started(&mut self) {
        if let Some(wait) = &mut self.account_wait {
            wait.retried = true;
        }
        self.wrapup_attempt = false;
        if let Some(retry) = &mut self.wrapup_retry {
            retry.started(false);
        }
    }

    /// A followed run ended with its answer or a stop: the changes starting
    /// a run makes are made now ([`Self::summary_started`]). The followed
    /// run is the run the earlier process sent: when that was a "Summarize
    /// history" attempt, a publication from it counts as that wrap-up's
    /// run, and a stop of it keeps the wrap-up's timer off.
    fn followed_run_started(&mut self, start: FollowStart) {
        let charged = self
            .wrapup_retry
            .as_ref()
            .is_some_and(wrapup_retry::Retry::charged);
        self.summary_started();
        if start.wrapup {
            if self.wrapup_target.is_some() {
                self.wrapup_attempt = true;
                if let Some(retry) = self.wrapup_retry.as_mut().filter(|_| charged) {
                    retry.charge();
                }
            } else {
                tracing::info!(
                    session = %self.key.session,
                    "ck-mc: historian: a followed wrap-up run has no wrap-up saved to count for; it ends as an ordinary run"
                );
            }
        }
    }

    fn summary_request(
        &self,
        settings: &Settings,
        from: u64,
        until: u64,
        emergency: bool,
        force_keep_last_compartment: bool,
    ) -> run::Request {
        let memory_enabled =
            self.memory_admissions(settings) && self.writable_memory_level().is_some();
        run::Request {
            payer_replacement: false,
            ask_spend_limit_now: false,
            newest_at_send: self.index.entries().last().map_or(0, |entry| entry.ordinal),
            read_wait: self.read_wait.handle(),
            limits: self.limits,
            session: self.key.clone(),
            trigger: None,
            // Retries and turn two belong to one summary attempt; keep them
            // on one harness even if Setup changes during the run.
            child_harness: self.child_harness.clone(),
            from,
            until,
            project_root: self.workdir.clone(),
            project: self.memory_project().map(str::to_owned),
            payer: self.summary_payer(),
            summaries: self.summaries.clone(),
            language: settings.language.clone(),
            memory_enabled,
            auto_promote: settings.auto_promote,
            observes_person: settings.observes_person,
            emergency,
            force_keep_last_compartment,
            memory_context: self.memory_context.clone(),
            keep_subagents: settings.keep_subagents,
            agent_id: self.agent_id.clone(),
            follow: None,
            floor_lift: None,
        }
    }

    /// At Setup in a new module process: a run that follows the first turn
    /// an earlier process sent for this session and never read, if there is
    /// one this process may follow ([`crate::summary::follow`]). It sends
    /// nothing, and its answer is published as an ordinary run's would be.
    /// It counts as the session's summary run, so no ordinary run starts
    /// beside it. A stop of the chat admitted in `stops` whose job the
    /// worker has not run yet leaves the record for the chat's next Setup.
    pub(crate) fn restart_follow(
        &mut self,
        settings: &Settings,
        stops: &crate::stop_session::Sessions,
    ) -> Option<run::Request> {
        self.summary_way().available().then_some(())?;
        if self.payer_gate() == Some(crate::summary::payer::Gate::Setup) {
            if let Some(db) = &self.db {
                crate::summary::follow::clear_payer_gate(db, &self.key);
            }
        }
        self.restart_follow_for(settings, stops)
    }

    pub(crate) async fn setup_follow(
        &mut self,
        settings: &Settings,
        stops: &Arc<crate::stop_session::Sessions>,
    ) -> Option<run::Request> {
        let way = self.summary_way();
        way.available().then_some(())?;
        if !self.management.managed() {
            return None;
        }
        if way == crate::personal::Way::OwnApp {
            self.restart_follow_for(settings, stops)
        } else if self.payer_gate() == Some(crate::summary::payer::Gate::Resting) {
            self.wake_payer_follow(settings, stops, false).await
        } else {
            self.restart_follow(settings, stops)
        }
    }

    /// Resuming a saved wrap-up is not a new Setup or a new person's request.
    pub(crate) fn resume_wrapup_follow(
        &mut self,
        settings: &Settings,
        stops: &crate::stop_session::Sessions,
    ) -> Option<run::Request> {
        self.summary_way().available().then_some(())?;
        if matches!(
            self.payer_gate(),
            Some(crate::summary::payer::Gate::Resting | crate::summary::payer::Gate::Setup)
        ) {
            return None;
        }
        self.restart_follow_for(settings, stops)
    }

    pub(crate) async fn payer_person_follow(
        &mut self,
        settings: &Settings,
        stops: &Arc<crate::stop_session::Sessions>,
    ) -> Option<run::Request> {
        crate::personal::way(self.personal(), crate::personal::Work::ManagedPayerFollow)
            .agents()
            .then_some(())?;
        use crate::summary::payer::Gate;
        match self.payer_gate()? {
            Gate::Resting => self.wake_payer_follow(settings, stops, true).await,
            _ => None,
        }
    }

    async fn wake_payer_follow(
        &mut self,
        settings: &Settings,
        stops: &Arc<crate::stop_session::Sessions>,
        person: bool,
    ) -> Option<run::Request> {
        use crate::summary::follow::{inherited, Inherited};
        if !self.features.summarizer || self.summarizing || self.has_pending_publication() {
            return None;
        }
        let db = self.db.clone()?;
        let prompts =
            crate::summary::prompts::SummaryPrompts::for_context(self.memory_context.as_ref()).ok();
        let key = self.key.clone();
        let from = self.summarized_through().map_or(1, |ordinal| ordinal + 1);
        let cut = self.cut_ordinal();
        let live = self.live_pack_authority.clone();
        let stops = Arc::clone(stops);
        let found = tokio::task::spawn_blocking(move || {
            if let Some(prompts) = prompts {
                inherited(
                    &db,
                    &key,
                    from,
                    cut,
                    prompts.categories.pack(),
                    Some(&live),
                    &stops,
                )
            } else {
                crate::summary::follow::inherited_without_memory_level(&db, &key, from, cut, &stops)
            }
        })
        .await
        .ok()??;
        let Inherited::Follow(follow) = found else {
            return None;
        };
        let follow = if person {
            follow.from_person()
        } else {
            *follow
        };
        let scope = self.writable_memory_level().unwrap_or_default();
        self.finish_follow(settings, &scope, follow)
    }

    fn restart_follow_for(
        &mut self,
        settings: &Settings,
        stops: &crate::stop_session::Sessions,
    ) -> Option<run::Request> {
        if !self.features.summarizer || self.summarizing || self.has_pending_publication() {
            return None;
        }
        let db = self.db.clone()?;
        let scope = self.writable_memory_level();
        let from = self.summarized_through().map_or(1, |ordinal| ordinal + 1);
        let cut = self.cut_ordinal();
        let prompts = scope.as_ref().and_then(|_| {
            crate::summary::prompts::SummaryPrompts::for_context(self.memory_context.as_ref()).ok()
        });
        let inherited = if let Some(prompts) = prompts {
            crate::summary::follow::inherited(
                &db,
                &self.key,
                from,
                cut,
                prompts.categories.pack(),
                Some(&self.live_pack_authority),
                stops,
            )
        } else {
            crate::summary::follow::inherited_without_memory_level(&db, &self.key, from, cut, stops)
        };
        let follow = match inherited? {
            crate::summary::follow::Inherited::Follow(follow) => *follow,
            crate::summary::follow::Inherited::GivenUp(lift) => {
                self.restore_floor_lift(lift.map(SpentLift::from));
                return None;
            }
        };
        self.finish_follow(settings, scope.as_deref().unwrap_or_default(), follow)
    }

    fn finish_follow(
        &mut self,
        settings: &Settings,
        scope: &str,
        follow: crate::summary::follow::Follow,
    ) -> Option<run::Request> {
        let follow = follow
            .admit_memory_scope(scope, self.workspace_head().map(|head| head.agent.as_str()))?;
        let (first, last) = follow.chunk();
        let emergency = follow.emergency();
        // The run is in flight and nothing else changes yet: what starting a
        // run changes in the chat's account wait and wrap-up retry is changed
        // when the follow ends with its answer or a stop, and a follow that
        // gives its run up leaves the chat as the restart left it
        // ([`Self::summary_finished`]).
        let mut request = self.run_in_flight(
            settings,
            first,
            last + 1,
            emergency,
            follow.force_keep_last_compartment(),
        );
        self.following_restart = Some(FollowStart {
            wrapup: follow.wrapup(),
        });
        // A floor lift the earlier process spent for this run is spent here
        // too: a run given up gives it back, a published one keeps it spent.
        self.run_start = Some(RunStart {
            lift: follow.floor_lift().cloned().map(SpentLift::from),
            emergency,
            through: self.summarized_through(),
        });
        request.follow = Some(follow);
        Some(request)
    }

    /// Take the same inputs as an ordinary run without marking the session busy.
    pub(crate) fn summary_lab_input(
        &self,
        settings: &Settings,
        from: u64,
        until: u64,
    ) -> run::lab::SessionInput {
        run::lab::SessionInput {
            request: self.summary_request(settings, from, until, false, false),
            embedding: settings.embedding.clone(),
            authority: self.authority.clone(),
        }
    }

    /// The session's clock for the drain quota: when the runner wrote the
    /// newest message, which a notice follows at once. Decisions then follow
    /// the transcript alone, as every other decision here does; the wall
    /// clock is used only before the first message.
    pub(super) fn clock(&self) -> i64 {
        self.index
            .entries()
            .last()
            .map(|entry| entry.written_at as i64)
            .filter(|written| *written > 0)
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_millis() as i64)
            })
    }

    /// Usage once this pass's drops land: the model's queued drops and the
    /// reasoning over its budget, as a share of the transcript the model
    /// sees, applied to the reported usage (`compartment-trigger.ts`,
    /// `estimateProjectedPostDropPercentage`). `None` when nothing would go.
    pub(super) fn usage_after_drops(&self, settings: &Settings, usage: f64) -> Option<f64> {
        let edited = self.edited(self.cut);
        let context = lanes::Context {
            index: &self.index,
            edited: &edited,
            protected_tools: &settings.protected_tools,
            keep_first_message: self.features.keep_first_message,
            signed_floor: self.signed_floor(),
        };
        // Only queued drops this pass can land count: one in the protected
        // tail waits for it to move on, as `build` does and as the plugin
        // credits only eligible pending drops.
        let usable = pass::usable_window(&self.conditions);
        let floor = settings
            .protected_tokens
            .unwrap_or_else(|| lanes::default_protected_tokens(usable));
        let cutoff = lanes::protected_cutoff(&context, floor);
        let mut wanted: Vec<(lanes::PartKey, lanes::Shape)> = self
            .queued
            .iter()
            .filter(|key| !lanes::in_protected_tail(&context, key, cutoff))
            .map(|key| (key.clone(), lanes::Shape::Requested))
            .collect();
        wanted.extend(self.age_reasoning_drops(&context, settings.keep_reasoning_tokens));
        let (_, covered) = lanes::drop_ops(&context, &wanted);
        let freed = freed_tokens(&context, &covered);
        let total: u64 = self
            .index
            .entries()
            .iter()
            .flat_map(|entry| crate::neutral::carried_parts(entry).map(move |part| (entry, part)))
            .filter(|(entry, part)| !edited.covers(&entry.mid, &part.id))
            .filter(|(entry, part)| !lanes::stripped_by_floor(context.signed_floor, entry, part))
            .map(|(_, part)| tokens::part(part))
            .sum();
        (freed > 0 && total > 0).then(|| {
            let remaining = total.saturating_sub(freed) as f64;
            let projected = usage * (1.0 - (freed as f64 / total as f64).min(1.0));
            let window = usable as f64;
            if window == 0.0 {
                return projected;
            }
            // Keep the transcript-ratio projection, but don't let notes added
            // since the measured request make the drops look sufficient.
            let fixed = (projected * window / 100.0 - remaining).max(0.0);
            projected + (self.notes.fixed_part(fixed) - fixed) / window * 100.0
        })
    }

    fn same_no_progress_history(&self, force: bool) -> bool {
        self.no_progress.as_ref().is_some_and(|(newest, retried)| {
            (!force || *retried)
                && crate::neutral::last_request_entry(self.index.entries())
                    .is_some_and(|entry| entry.mid == *newest)
        })
    }

    /// Whether a run would read the same history a run before it failed to
    /// summarize, as the plugin's `historian-history-wait.ts`: it waits for a
    /// newer message, so a failing summary does not pay for the same input on
    /// every pass. In the force band it may try once more.
    pub(super) fn waits_for_new_history(&mut self, force: bool) -> bool {
        let waits = self.same_no_progress_history(force);
        if !waits {
            if force && self.same_no_progress_history(false) {
                if let Some((_, retried)) = &mut self.no_progress {
                    *retried = true;
                }
            } else {
                self.no_progress = None;
            }
        }
        waits
    }

    /// A run published nothing: wait for newer history before the next.
    fn record_no_progress(&mut self, settings: &Settings) {
        let Some(newest) =
            crate::neutral::last_request_entry(self.index.entries()).map(|entry| entry.mid.clone())
        else {
            return;
        };
        let force = pass::in_force_band(&self.pressure(), settings);
        let retried = match &self.no_progress {
            Some((previous, retried)) if *previous == newest => *retried || force,
            _ => force,
        };
        self.no_progress = Some((newest, retried));
    }

    /// Whether the account wait lets the run due now start, and how. `None`
    /// holds it back; the first run held back in a wait is logged, later
    /// ones are not. From 95% usage, where a primary session's turns wait
    /// for its summary, one run per newest message may start inside the
    /// wait: the account may have recovered, and the alternative is a
    /// refused turn. A refused try leaves nothing to retry until a newer
    /// message arrives.
    pub(super) fn account_wait_admits(&mut self, usage: f64) -> Option<AccountAdmit> {
        self.account_wait_admits_at(usage, crate::summary::account_wait::now_ms())
    }

    pub(crate) fn waits_for_own_app(&self) -> Option<bool> {
        if !self.personal() {
            return None;
        }
        let refusal = &self.account_wait.as_ref()?.refusal;
        (refusal.own_app_setup() == Some(self.key.harness.as_str()))
            .then(|| refusal.own_app_notice().is_some())
    }

    pub(crate) fn release_own_app_wait(&mut self, setup: bool) -> bool {
        if self
            .waits_for_own_app()
            .is_some_and(|notice| setup || notice)
        {
            self.account_wait = None;
            self.app_rounds_without_result = 0;
            self.set_no_model(None);
            return true;
        }
        false
    }

    pub(super) fn own_app_wait_is_lasting(&self) -> bool {
        self.account_wait
            .as_ref()
            .is_some_and(|wait| wait.refusal.own_app_lasting())
    }

    pub(super) fn account_wait_admits_at(&mut self, usage: f64, now: i64) -> Option<AccountAdmit> {
        self.account_wait_admits_for(usage, now, false)
    }

    pub(super) fn account_wait_admits_for(
        &mut self,
        usage: f64,
        now: i64,
        wrapup: bool,
    ) -> Option<AccountAdmit> {
        if self.payer_blocks(now) && !(wrapup && self.wrapup_may_pass_lost_gate()) {
            return None;
        }
        let placement_hold = self.placement_hold_until(now);
        let newest =
            crate::neutral::last_request_entry(self.index.entries()).map(|entry| entry.mid.clone());
        let session = &self.key.session;
        let Some(waiting) = &mut self.account_wait else {
            // A placement hold is saved with the session, so it still holds
            // after a restart before `account_wait` (in memory only) is set.
            return if placement_hold.is_some() {
                None
            } else {
                Some(AccountAdmit::NoWait)
            };
        };
        if !waiting.holds(now) && placement_hold.is_none() {
            return Some(AccountAdmit::AfterWait);
        }
        // Inside the ten-minute placement hold no automatic summary starts,
        // not even at emergency usage: only a person's own request starts sooner.
        if usage >= 95.0
            && placement_hold.is_none()
            && newest.is_some()
            && waiting.emergency_at != newest
            && waiting.refusal.code != crate::summary::account_wait::ROUTING_NOT_READY
            && waiting.refusal.person_ending.is_none()
            && !waiting.refusal.own_app_lasting()
        {
            return Some(AccountAdmit::Emergency(newest));
        }
        if !waiting.skip_logged {
            waiting.skip_logged = true;
            tracing::info!(
                %session,
                usage_pct = %format_args!("{:.0}", usage),
                until_at_ms = %waiting.refusal.until_ms,
                code = %waiting.refusal.code,
                operation = %waiting.refusal.send.name(),
                "ck-mc: session: summary skipped while waiting to send"
            );
        }
        None
    }

    /// The ten-minute floor left by a changed spending approval, if it still holds.
    pub(super) fn placement_hold_until(&self, now: i64) -> Option<i64> {
        self.drain
            .placement_hold_until_ms
            .filter(|until| now < *until)
    }

    /// A run [`Session::account_wait_admits`] let through has started.
    pub(super) fn note_account_run(&mut self, admitted: AccountAdmit, usage: f64) {
        self.drain.placement_hold_until_ms = None;
        let session = &self.key.session;
        match admitted {
            AccountAdmit::NoWait => {}
            AccountAdmit::AfterWait => {
                if let Some(waiting) = self.account_wait.take() {
                    tracing::info!(
                        %session,
                        until_at_ms = %waiting.refusal.until_ms,
                        "ck-mc: session: the first summary run after the account wait started"
                    );
                }
            }
            AccountAdmit::Emergency(newest) => {
                if let Some(waiting) = &mut self.account_wait {
                    waiting.emergency_at = newest;
                    tracing::info!(
                        %session,
                        usage_pct = %format_args!("{:.0}", usage),
                        until_at_ms = %waiting.refusal.until_ms,
                        "ck-mc: session: summary run started inside the account wait: one try for this history"
                    );
                }
            }
        }
    }

    /// The runner held a summarizer send back until an account has room:
    /// no summary run starts for this session before the time it named. A
    /// try at emergency usage that met it again keeps its mark, so the next
    /// such try waits for newer history.
    pub(crate) fn account_refused(&mut self, wait: crate::summary::account_wait::AccountWait) {
        self.account_refused_at(wait, None);
    }

    /// [`Session::account_refused`] for a run that met the wait with
    /// `emergency_at` as its history: a run started at emergency usage,
    /// which asks again only once newer history arrives. A refusal received
    /// before the session's last served run is ignored: a second turn's wait
    /// can arrive after a later first turn found the accounts open again.
    fn account_refused_at(
        &mut self,
        wait: crate::summary::account_wait::AccountWait,
        emergency_at: Option<String>,
    ) {
        if wait.at_ms < self.last_served_ms {
            return;
        }
        if wait.is_placement_changed() {
            self.drain.placement_hold_until_ms = Some(wait.until_ms);
        }
        let emergency_at = emergency_at.or_else(|| {
            self.account_wait
                .take()
                .and_then(|waiting| waiting.emergency_at)
        });
        let seconds = (wait.until_ms - crate::summary::account_wait::now_ms()).max(0) / 1000;
        if wait.person_ending.is_some() {
            tracing::info!(
                session = %self.key.session,
                until_at_ms = %wait.until_ms,
                wait_secs = %seconds,
                operation = %wait.send.name(),
                code = %wait.code,
                "ck-mc: session: summaries wait for a person after a child run ended"
            );
        } else {
            tracing::info!(
                session = %self.key.session,
                until_at_ms = %wait.until_ms,
                wait_secs = %seconds,
                operation = %wait.send.name(),
                code = %wait.code,
                "ck-mc: session: summaries wait because the runner held back a request"
            );
        }
        if let Some(no_model) = self
            .summarizer_status
            .as_mut()
            .and_then(|status| status.no_model.as_mut())
        {
            no_model.waits = wait.no_model.is_some();
        }
        self.account_wait = Some(crate::summary::account_wait::Waiting::new(
            wait,
            emergency_at,
        ));
        self.move_wrapup_deadline_to_wait();
    }

    /// The session's summaries wait for an account right now.
    pub(super) fn summaries_wait_for_account(&self) -> bool {
        let now = crate::summary::account_wait::now_ms();
        self.payer_blocks(now)
            || self.placement_hold_until(now).is_some()
            || self
                .account_wait
                .as_ref()
                .is_some_and(|waiting| waiting.holds(now))
    }

    pub(crate) fn payer_gate(&self) -> Option<crate::summary::payer::Gate> {
        crate::summary::follow::payer_gate(self.db.as_ref()?, &self.key)
    }

    pub(super) fn payer_blocks(&self, now: i64) -> bool {
        self.payer_gate().is_some_and(|gate| {
            gate.blocks(
                now,
                self.index.entries().last().map_or(0, |entry| entry.ordinal),
            )
        })
    }

    pub(super) fn wrapup_may_pass_lost_gate(&self) -> bool {
        self.wrapup_target.is_some()
            && matches!(
                self.payer_gate(),
                Some(crate::summary::payer::Gate::Lost { .. })
            )
    }

    fn restore_floor_lift(&mut self, lift: Option<SpentLift>) {
        if let Some(lift) = lift {
            self.floor_pending_for = lift.mark;
            self.floor_lifted_for = lift.lifted_before;
        }
    }

    /// A summarizer run ended. New summaries are stored. Outside a person's
    /// ongoing wrap-up, a pass at the execute threshold can use them now.
    ///
    /// Returns the conversation the two-pass historian's second turn
    /// continues, once its first turn's summaries and candidates are stored.
    pub async fn summary_finished<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        mut result: Result<Option<run::Summarized>, run::SummaryError>,
        now_ms: i64,
    ) -> Option<run::Continuation> {
        use super::wrapup_retry::Cause;
        if !self.management.managed() {
            self.summarizing = false;
            self.following_restart = None;
            self.run_start = None;
            self.reservation = None;
            return None;
        }

        // A followed run comes first, before anything here writes to the
        // chat. One that gave its run up changes nothing in the chat but
        // what the run itself held: it is no longer in flight, and the floor
        // lift it spent is given back. One that ends with its answer or a
        // stop now makes the changes starting a run makes, and ends as a
        // sent run ends.
        if let Some(start) = self.following_restart.take() {
            if matches!(result, Ok(None)) {
                self.summarizing = false;
                let lift = self.run_start.take().and_then(|start| start.lift);
                self.restore_floor_lift(lift);
                return None;
            }
            self.followed_run_started(start);
        }
        // For the chat's own summaries this is a run without a result. Only a
        // wrap-up has to know more, because it would ask again.
        let nothing_until = match result {
            Err(run::SummaryError::NothingToShow { until }) => {
                result = Ok(None);
                Some(until)
            }
            _ => None,
        };
        let session_stopped = result
            .as_ref()
            .is_err_and(|error| error.is_stopped() && !error.input_deleted());
        if session_stopped && self.wrapup_attempt {
            self.stop_wrapup_retry();
        }
        let stopped = match result {
            Err(run::SummaryError::SessionStopped(error)) => {
                result = Err(*error);
                true
            }
            _ => false,
        };
        match &mut result {
            Err(
                run::SummaryError::NeverRan(wait) | run::SummaryError::PaidThenWait { wait, .. },
            ) if wait.code == crate::summary::account_wait::ROUTING_NOT_READY => {
                wait.back_off_routing_retry(self.routing_not_ready_streak);
                self.routing_not_ready_streak = self.routing_not_ready_streak.saturating_add(1);
            }
            _ => self.routing_not_ready_streak = 0,
        }
        match &mut result {
            Err(
                run::SummaryError::NeverRan(wait) | run::SummaryError::PaidThenWait { wait, .. },
            ) if wait.app_tried_out() => {
                wait.back_off_app_round(self.app_rounds_without_result);
                self.app_rounds_without_result = self.app_rounds_without_result.saturating_add(1);
            }
            Ok(Some(_)) => self.app_rounds_without_result = 0,
            _ => {}
        }
        match &mut result {
            Err(run::SummaryError::AccountWait(wait)) if session_stopped => {
                wait.disable_route_change_retry();
            }
            Err(run::SummaryError::PaidThenWait { wait, .. }) => {
                wait.disable_route_change_retry();
            }
            _ => {}
        }
        self.summarizing = false;
        // The status names what the newest try met, so every ended run
        // replaces it: with this run's refusal, or with nothing.
        self.set_no_model(result.as_ref().err().and_then(run::SummaryError::no_model));
        let reservation = self.reservation.take();
        let RunStart {
            lift,
            emergency,
            through,
        } = self.run_start.take().unwrap_or(RunStart {
            lift: None,
            emergency: false,
            through: self.summarized_through(),
        });
        let summarized = match result {
            Err(error) if error.input_deleted() => {
                if let Some(reservation) = reservation {
                    self.drain.release(reservation);
                }
                self.restore_floor_lift(lift);
                return None;
            }
            Ok(Some(summarized)) => {
                // The runner served the summarizer, so whatever account wait
                // an earlier send met is over, and an older one that arrives
                // late is stale.
                self.account_wait = None;
                if let Some(db) = &self.db {
                    crate::summary::follow::clear_payer_gate(db, &self.key);
                }
                self.drain.placement_hold_until_ms = None;
                self.last_served_ms = crate::summary::account_wait::now_ms();
                summarized
            }
            Ok(None) => {
                if let Some(reservation) = reservation {
                    self.drain.release(reservation);
                }
                self.restore_floor_lift(lift);
                self.record_no_progress(settings);
                if !nothing_until.is_some_and(|until| self.end_wrapup_at_summaries(until, now_ms)) {
                    self.wrapup_without_publication(now_ms, Cause::Empty);
                }
                return None;
            }
            // A wait or a proven never-run send says nothing against the
            // summarizer. Release its reservation, restore the saved
            // protected-tail floor state, and use the retry deadline
            // without recording a summary failure.
            Err(run::SummaryError::AccountWait(wait) | run::SummaryError::NeverRan(wait)) => {
                let party = wait.party();
                if let Some(reservation) = reservation {
                    self.drain.release(reservation);
                }
                self.restore_floor_lift(lift);
                // At 95% of the window or more, a session inside an account
                // wait gets one summary try per history. A run that started
                // there records the newest request as the history it tried,
                // so the next such try waits for newer history.
                let emergency_at = emergency
                    .then(|| crate::neutral::last_request_entry(self.index.entries()))
                    .flatten()
                    .map(|entry| entry.mid.clone());
                self.account_refused_at(wait, emergency_at);
                self.wrapup_without_publication(now_ms, Cause::Waiting(party));
                return None;
            }
            Err(run::SummaryError::Payer(_)) => {
                if let Some(reservation) = reservation {
                    self.drain.release(reservation);
                }
                self.restore_floor_lift(lift);
                self.wrapup_without_publication(
                    now_ms,
                    Cause::Waiting(crate::summary::account_wait::Party::Capacity),
                );
                return None;
            }
            Err(run::SummaryError::OutcomeUnknown(_)) if !self.wrapup_attempt => {
                if let Some(reservation) = reservation {
                    self.drain.release(reservation);
                }
                self.restore_floor_lift(lift);
                self.wrapup_without_publication(now_ms, Cause::Failure);
                return None;
            }
            // The summarizer failed: the reservation stays spent, so a broken
            // summarizer does not run again on every pass. Restore the lift
            // so a provider that recovers can retry the same history while
            // quota lasts, unlike an empty result that waits for new history.
            Err(error) => {
                self.restore_floor_lift(lift);
                if let run::SummaryError::PaidThenWait { wait, .. } = &error {
                    let emergency_at = emergency
                        .then(|| crate::neutral::last_request_entry(self.index.entries()))
                        .flatten()
                        .map(|entry| entry.mid.clone());
                    self.account_refused_at(wait.clone(), emergency_at);
                }
                if stopped {
                    // The reservation and backoff still protect the model,
                    // but the person's stop is not recorded as a summary failure.
                    self.drain.record_failure(self.clock());
                } else {
                    if !matches!(error, run::SummaryError::TranscriptReadWait(_)) {
                        tracing::warn!(session = %self.key.session, %error, "ck-mc: session: summary failed");
                    }
                    self.record_summary_failure(error.to_string());
                }
                self.wrapup_without_publication(now_ms, Cause::Failure);
                return None;
            }
        };
        if summarized.validated.compartments.is_empty() {
            if let Some(telemetry) = &summarized.telemetry {
                telemetry.ended_early(None);
            }
            // The validator rejects replies with no compartments and keeps
            // at least one in every valid reply. If an empty completion is
            // supplied here, a lifted run still keeps its reservation spent.
            if let Some(reservation) = reservation.filter(|_| lift.is_none()) {
                self.drain.release(reservation);
            }
            self.restore_floor_lift(lift);
            self.record_no_progress(settings);
            self.wrapup_without_publication(now_ms, Cause::Empty);
            return None;
        }
        // The facts are candidates for the second turn, stored with the
        // publication; they never become memories here. Without a writable
        // memory level, the publication records only the completed send.
        let mut publication = PendingPublication {
            recall: self.publication_recall(&summarized.validated, now_ms),
            result: summarized,
            error: String::new(),
            previous_through: through,
        };
        // An edit can arrive while the historian is answering, before this
        // worker gets its notice. Prove the covered words before any write.
        match self.publication_is_current(client, &publication).await {
            Some(true) => {}
            Some(false) => {
                publication.error = "the covered transcript no longer matches".into();
                self.give_up_publication(publication, now_ms);
                return None;
            }
            None => {
                publication.error = "could not read the covered transcript".into();
                self.pending_publication = Some(Box::new(publication));
                return None;
            }
        }
        let mut delays = PUBLICATION_BACKOFF_MS.into_iter();
        let mut retried = false;
        while let Err(failed) = self.store_publication(&publication, now_ms) {
            publication.error = failed.error;
            if failed.fault != PublishFault::Passing {
                if let Some(held) = self.give_up_unstorable(publication, failed.fault, now_ms) {
                    self.hold_publication(held);
                }
                return None;
            }
            let Some(delay) = delays.next() else {
                self.hold_publication(publication);
                return None;
            };
            if !retried {
                tracing::warn!(
                    session = %self.key.session,
                    error = %publication.error,
                    "ck-mc: session: storing summaries failed, retrying"
                );
            }
            retried = true;
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            match self.publication_is_current(client, &publication).await {
                Some(true) => {}
                Some(false) => {
                    self.give_up_publication(publication, now_ms);
                    return None;
                }
                None => {
                    self.hold_publication(publication);
                    return None;
                }
            }
        }
        if retried {
            tracing::info!(
                session = %self.key.session,
                "ck-mc: session: summary publication recovered"
            );
        }
        self.show_publication(client, settings, publication.result, now_ms)
            .await
    }

    fn hold_publication(&mut self, publication: PendingPublication) {
        tracing::warn!(
            session = %self.key.session,
            error = %publication.error,
            "ck-mc: session: holding validated summaries for the next job"
        );
        self.pending_publication = Some(Box::new(publication));
    }

    pub(crate) fn has_pending_publication(&self) -> bool {
        self.pending_publication.is_some()
    }

    pub(crate) fn take_deleted_summary_input(&mut self) -> bool {
        std::mem::take(&mut self.summary_input_deleted)
    }

    /// Retry before the next view or summary decision. A failed transcript
    /// read is not evidence that the words changed, so keep the result held.
    pub(crate) async fn retry_summary_publication<C: RunnerClient>(
        &mut self,
        client: &C,
        now_ms: i64,
    ) -> Option<run::Continuation> {
        let publication = self.pending_publication.take()?;
        match self.publication_is_current(client, &publication).await {
            Some(true) => {}
            Some(false) => {
                self.give_up_publication(*publication, now_ms);
                return None;
            }
            None => {
                self.pending_publication = Some(publication);
                return None;
            }
        }
        if let Err(failed) = self.store_publication(&publication, now_ms) {
            let mut publication = publication;
            publication.error = failed.error;
            self.pending_publication = match failed.fault {
                PublishFault::Passing => Some(publication),
                fault => self
                    .give_up_unstorable(*publication, fault, now_ms)
                    .map(Box::new),
            };
            return None;
        }
        tracing::info!(
            session = %self.key.session,
            "ck-mc: session: held summary publication recovered"
        );
        // Store first; the incoming job decides whether the prompt may change,
        // from the runner's view, the context usage, and whether recent signed
        // thinking must be kept byte for byte.
        self.accept_publication(publication.result, now_ms)
    }

    async fn publication_is_current<C: RunnerClient>(
        &self,
        client: &C,
        publication: &PendingPublication,
    ) -> Option<bool> {
        let source = &publication.result.source;
        // Summaries dropped since the run started leave a gap before its own,
        // and a cut at its end would hide the messages in that gap.
        if self.cut_ordinal().is_some_and(|cut| cut >= source.from)
            || self.summarized_through() != publication.previous_through
        {
            return Some(false);
        }
        // The job that brought an undo or edit may not have updated the
        // index yet. Compare the runner's raw transcript, not just endpoints.
        let reader = self.read_wait.reader(client);
        crate::reads::full_range(
            &reader,
            &self.key,
            source.from,
            source.until,
            self.limits,
            crate::reads::Purpose::PublicationCheck,
            |_| false,
        )
        .await
        .ok()
        .map(|entries| source.matches(&entries))
    }

    fn give_up_publication(&mut self, publication: PendingPublication, now_ms: i64) {
        if let Some(telemetry) = &publication.result.telemetry {
            telemetry.stale();
        }
        tracing::warn!(
            session = %self.key.session,
            error = %publication.error,
            "ck-mc: session: discarding a held summary after its transcript changed"
        );
        let error = format!(
            "discarding a held summary after its transcript changed: {}",
            publication.error
        );
        self.record_summary_failure(error);
        self.wrapup_without_publication(now_ms, super::wrapup_retry::Cause::Failure);
    }

    /// Give up a summary that can never be stored. While it was held, no
    /// other summary could start; a later run reads its messages again.
    ///
    /// The summary comes back, to be held, when its numbers are taken by rows
    /// this session can't take in. The next run would then summarize the same
    /// messages under the same numbers, and be paid for nothing each time.
    fn give_up_unstorable(
        &mut self,
        publication: PendingPublication,
        fault: PublishFault,
        now_ms: i64,
    ) -> Option<PendingPublication> {
        if fault == PublishFault::InputDeleted {
            self.summary_input_deleted = true;
            return None;
        }
        // When an earlier try was stored after all, the rows are there and
        // the session doesn't know them: the next summary would then collide
        // with them as this one did.
        let before = self.summarized_through();
        let stored = self.load_summaries() && self.summarized_through() > before;
        if stored {
            self.summary_unshown = true;
            self.note_stretch_check();
        } else if fault != PublishFault::Over {
            return Some(publication);
        }
        tracing::warn!(
            session = %self.key.session,
            error = %publication.error,
            "ck-mc: session: discarding a summary that can't be stored"
        );
        self.record_summary_failure(format!(
            "discarding a summary that can't be stored: {}",
            publication.error
        ));
        self.wrapup_without_publication(now_ms, super::wrapup_retry::Cause::Failure);
        None
    }

    fn record_summary_failure(&mut self, error: String) {
        let now = self.clock();
        self.app.failures += 1;
        self.app.failures_since_success += 1;
        self.app.last_error = Some(error);
        self.app.last_error_at_ms = Some(now);
        self.drain.record_failure(now);
    }

    fn publication_recall(
        &self,
        validated: &crate::summary::validate::ValidatedChunk,
        now_ms: i64,
    ) -> crate::context_db::Recall {
        // Store at most one primer candidate per run, the first.
        let primer = match (self.memory_project(), validated.primer_candidates.first()) {
            (Some(project), Some(candidate)) => {
                let origin = candidate.origin_compartment_index;
                let source = origin
                    .and_then(|at| at.checked_sub(1))
                    .and_then(|index| validated.compartments.get(index as usize))
                    .or(validated.compartments.first());
                let source_time = source
                    .and_then(|summary| {
                        self.index
                            .entries()
                            .iter()
                            .find(|entry| entry.mid == summary.start_message_id)
                    })
                    .map_or(now_ms, |entry| entry.written_at as i64);
                Some(crate::context_db::PrimerSource {
                    project: project.to_owned(),
                    question: candidate.question.clone(),
                    origin,
                    source_time,
                })
            }
            _ => None,
        };
        let observed = self
            .authority
            .as_ref()
            .is_none_or(crate::memory_levels::Authority::may_observe);
        let observations = validated
            .user_observations
            .iter()
            .filter(|_| observed)
            .map(|observation| {
                let source = observation
                    .origin_compartment_index
                    .and_then(|at| at.checked_sub(1))
                    .and_then(|index| validated.compartments.get(index as usize));
                let (start, end) = match source {
                    Some(summary) => (summary.start_message, summary.end_message),
                    None => (
                        validated
                            .compartments
                            .first()
                            .map_or(0, |c| c.start_message),
                        validated.compartments.last().map_or(0, |c| c.end_message),
                    ),
                };
                crate::context_db::ObservationSource {
                    category: observation.category.clone(),
                    content: observation.content.clone(),
                    start_ordinal: start,
                    end_ordinal: end,
                    profile: self
                        .authority
                        .as_ref()
                        .and_then(|authority| authority.profile.clone()),
                    project_id: self
                        .memory_context
                        .as_ref()
                        .and_then(|context| context.project_id.clone()),
                    workspace_id: self.memory_workspace().map(str::to_owned),
                }
            })
            .collect();
        crate::context_db::Recall {
            events: validated.events.clone(),
            primer,
            observations,
            project: self.memory_project().map(str::to_owned),
        }
    }

    fn store_publication(
        &self,
        publication: &PendingPublication,
        now_ms: i64,
    ) -> Result<(), crate::context_db::PublishFailed> {
        if let Some(db) = &self.db {
            let obsolete = crate::context_db::Obsolete {
                reverted_from: self.reverted_summaries.map(|reverted| reverted.sequence()),
                damaged_from: self.damaged_summaries_from,
            };
            let child = publication.result.source.child();
            let fact = child.map(crate::attribution::fact_id);
            let stored = db.publish_summaries_with_receipt(
                &self.key.harness,
                &self.key.session,
                &publication.result.validated.compartments,
                publication.result.publication.as_ref(),
                &publication.recall,
                obsolete,
                child.zip(fact.as_deref()),
                now_ms,
            )?;
            if let Some(telemetry) = &publication.result.telemetry {
                telemetry.published(
                    &publication.result.validated,
                    &stored.ids,
                    stored.events,
                    publication
                        .result
                        .publication
                        .as_ref()
                        .map(|p| p.send.publication_id.as_str()),
                );
            }
        }
        Ok(())
    }

    fn accept_publication(
        &mut self,
        summarized: run::Summarized,
        now_ms: i64,
    ) -> Option<run::Continuation> {
        let run::Summarized {
            validated,
            continuation,
            telemetry,
            ..
        } = summarized;
        self.note_stretch_publication(!validated.compartments.is_empty());
        self.no_progress = None;
        // Stored together with these summaries, the delete is done.
        self.reverted_summaries = None;
        self.damaged_summaries_from = None;
        self.app_projection.summaries_dirty = true;
        self.summaries
            .extend(validated.compartments.iter().map(|compartment| {
                let mut stored = StoredCompartment::from(compartment);
                stored.created_at = now_ms;
                stored
            }));
        if !validated.compartments.is_empty() {
            self.advance_wrapup(true, now_ms);
            // Storage succeeded even if the runner cannot show the summaries yet.
            self.app.failures_since_success = 0;
            self.summary_unshown = true;
            tracing::info!(
                session = %self.key.session,
                summary_count = %validated.compartments.len(),
                through_ordinal = %validated.compartments.last().map_or(0, |compartment| compartment.end_message),
                "ck-mc: session: published summaries"
            );
        }
        if self.writable_memory_level().is_none() {
            tracing::info!(
                session = %self.key.session,
                "ck-mc: session: no second summary turn: the session has no memory level it can write to"
            );
        }
        continuation
            .filter(|_| self.db.is_some())
            .map(|mut continuation| {
                continuation.telemetry = telemetry;
                continuation
            })
    }

    async fn show_publication<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        summarized: run::Summarized,
        now_ms: i64,
    ) -> Option<run::Continuation> {
        let person_wrapup = self.person_wrapup();
        let continuation = self.accept_publication(summarized, now_ms);
        // The last summary of a harness switch's wrap-up: the worker hands
        // over a fully rebuilt view right after this, and a view built here
        // would only be replaced by it.
        if self.switch_view_pending() || self.host_handover_due() {
            return continuation;
        }
        self.wrapup_waiting_history(now_ms);
        // The signed-thinking hold applies here as on a notice: the summary
        // lands on the next pass the hold lets through.
        let must_fit = self.refused_request_over();
        let pressure = self.pressure();
        if !must_fit
            && !pass::in_force_band(&pressure, settings)
            && !self.numbers_view_due()
            && ((person_wrapup && self.wrapup_flush_pending())
                || self.wrapup_visible_summaries() < self.summaries.len())
        {
            return continuation;
        }
        let execute = pass::at_execute(&pressure, settings)
            && !self.signed_thinking_held(&pressure, settings);
        // A request that did not fit waits for this summary, but the last
        // reading is from before it. Nothing cached or signed is worth
        // keeping for a request that can't be sent.
        if execute || must_fit {
            let (view, _) = self.build_now(client, settings).await;
            if let Some(view) = view {
                self.publish(client, view).await;
            }
        }
        continuation
    }

    /// The second turn a two-pass summary's first turn calls for.
    pub fn turn_two_job(
        &self,
        settings: &Settings,
        continuation: run::Continuation,
    ) -> Option<crate::summary::two_pass::turn_two::Job> {
        self.summary_way().available().then_some(())?;
        Some(crate::summary::two_pass::turn_two::Job {
            owner: self.key.clone(),
            project: self.writable_memory_level()?,
            project_root: self.workdir.clone(),
            continuation,
            memory_enabled: self.memory_admissions(settings),
            auto_promote: settings.auto_promote,
            embedding: settings.embedding.clone(),
            authority: self.authority.clone(),
            agent_id: self.agent_id.clone(),
        })
    }

    /// The recovery of the second-turn replies an earlier module process saved
    /// for this chat and did not apply, if there are any. Asked after each
    /// Setup and notice, because the chat's memory pack can arrive later than
    /// its Setup; once the pack is known, the store is read once.
    pub(crate) async fn saved_turn_two(
        &mut self,
        settings: &Settings,
        payer_wake: bool,
    ) -> Option<crate::summary::two_pass::turn_two::Job> {
        self.summary_way().available().then_some(())?;
        if !self.management.managed() {
            return None;
        }
        use crate::summary::two_pass::turn_two::{saved_reply_or_payer, SavedReply};
        if (self.saved_turn_two_asked && !payer_wake) || !self.features.summarizer {
            return None;
        }
        let db = self.db.clone()?;
        let project = self.writable_memory_level()?;
        let prompts =
            crate::summary::prompts::SummaryPrompts::for_context(self.memory_context.as_ref())
                .ok()?;
        let owner = self.key.clone();
        let root = self.workdir.clone();
        let live = self.live_pack_authority.clone();
        let keep = settings.keep_subagents;
        let app = self.personal();
        let saved = tokio::task::spawn_blocking(move || {
            saved_reply_or_payer(
                &db, &owner, &project, root, &live, prompts, keep, payer_wake, app,
            )
        })
        .await
        .ok()?;
        let continuation = match saved {
            Ok(SavedReply::Waiting) => return None,
            Ok(SavedReply::Nothing) => None,
            Ok(SavedReply::Ready(continuation)) => Some(*continuation),
            Err(error) => {
                tracing::warn!(session = %self.key.session, %error, "ck-mc: turn two: reading replies saved before a restart failed; the chat's next second turn takes them up");
                None
            }
        };
        self.saved_turn_two_asked = true;
        self.turn_two_job(settings, continuation?)
    }
}

#[cfg(test)]
#[path = "refused_memory_tests.rs"]
mod refused_memory_tests;

#[cfg(test)]
#[path = "restart_follow_tests.rs"]
pub(super) mod restart_follow_tests;

#[cfg(test)]
#[path = "restart_follow_summary_only_tests.rs"]
mod restart_follow_summary_only_tests;

#[cfg(test)]
#[path = "placement_tests.rs"]
mod placement_tests;
