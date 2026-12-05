//! The `ctx_reduce` and `ctx_keep` reminders a pass sends.

use super::*;
use crate::{client::ClientError, nudges};
use std::time::Duration;
use tokio::time::Instant;

const FALLBACK_INTERVAL: Duration = Duration::from_secs(3_600);

/// A runner's plan can outlive a module build, but Setup can also replace it.
/// Keep the observation in memory, separate from the durable reminder cadence.
#[derive(Clone, Debug, Default)]
pub(super) struct ReduceReminderPlan {
    v1_until: Option<Instant>,
    last_logged: Option<Instant>,
}

impl ReduceReminderPlan {
    pub(super) fn setup(&mut self) {
        self.v1_until = None;
    }

    fn use_v1(&self, now: Instant) -> bool {
        self.v1_until.is_some_and(|until| now < until)
    }

    /// Also decide whether to log; Setup does not reset the log's rate limit.
    fn refused_v2(&mut self, now: Instant) -> bool {
        self.v1_until = Some(now + FALLBACK_INTERVAL);
        if self
            .last_logged
            .is_some_and(|last| now - last < FALLBACK_INTERVAL)
        {
            return false;
        }
        self.last_logged = Some(now);
        true
    }
}

fn refused_template(error: &ClientError) -> bool {
    error.code.as_deref() == Some("invalid_params")
        && !error.outcome_unknown
        && match &error.detail {
            Some(detail) => detail.get("field").and_then(Value::as_str) == Some("template"),
            None => matches!(
                error.refusal_message.as_deref(),
                Some(
                    "cannot render the sender's template: UnknownTemplate"
                        | "the send's template cannot render"
                )
            ),
        }
}

impl Session {
    /// Send the `ctx_reduce` reminders this pass calls for (see
    /// [`crate::nudges`]), measured on what the model sees now.
    pub(super) async fn remind<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        rebuilt: bool,
        cut_moved: bool,
    ) {
        let _timing = crate::notice_cost_timing::span("session.remind");
        if self.index.entries().is_empty() {
            return;
        }
        let edited = self.edited(None);
        let context = lanes::Context {
            index: &self.index,
            edited: &edited,
            protected_tools: &settings.protected_tools,
            keep_first_message: self.features.keep_first_message,
            signed_floor: self.signed_floor(),
        };
        let floor = settings.protected_tokens.unwrap_or_else(|| {
            lanes::default_protected_tokens(pass::usable_window(&self.conditions))
        });
        let protected_from = lanes::protected_cutoff(&context, floor);
        let measurement = nudges::measure(&context, protected_from, &self.queued, self.cut);
        let turns = self.pruned_turns + nudges::person_turns(self.index.entries());
        let reminders = self.nudges.decide(&measurement, rebuilt, turns, cut_moved);
        let sends = [
            (reminders.tool_result, nudges::REMINDER_KIND),
            (reminders.ceiling, nudges::CEILING_KIND),
        ];
        for (template_kind, kind) in sends {
            let Some(template_kind) = template_kind else {
                continue;
            };
            if self
                .send_reduce_reminder(client, &measurement, template_kind, kind)
                .await
                && kind == nudges::CEILING_KIND
            {
                self.nudges.ceiling_sent = true;
            }
        }
    }

    async fn send_reduce_reminder<C: RunnerClient>(
        &mut self,
        client: &C,
        measurement: &nudges::Measurement,
        template_kind: &str,
        kind: &str,
    ) -> bool {
        let mut v1 = self.reduce_reminder_plan.use_v1(Instant::now());
        loop {
            let Some(send_id) = self.next_reminder_id(kind) else {
                return false;
            };
            let template = if v1 {
                nudges::reminder_v1(template_kind, measurement)
            } else {
                nudges::reminder(template_kind, measurement)
            };
            let request = self.reminder(client, send_id, template, kind).await;
            let Err(error) = client.send(&self.key, request).await else {
                return true;
            };
            if v1 || !refused_template(&error) {
                tracing::warn!(
                    session = %self.key.session,
                    ?error,
                    "ck-mc: session: session.send failed"
                );
                return false;
            }
            if self.reduce_reminder_plan.refused_v2(Instant::now()) {
                tracing::info!(
                    session = %self.key.session,
                    "ck-mc: session: the runner's plan predates this build's reminder templates; sending the earlier form"
                );
            }
            v1 = true;
        }
    }

    /// ck-mc measures usage only from the conditions' `last_prompt_tokens`.
    /// A runner that leaves it out while its steps report usage keeps the
    /// session below every threshold for good, so say so once per session.
    pub(super) fn warn_if_prompt_size_missing(
        &mut self,
        entries: &[cortexkit_role_compaction::read::Entry],
    ) {
        if self.warned_no_prompt || self.conditions.last_prompt_tokens.is_some() {
            return;
        }
        let reported = entries
            .iter()
            .rev()
            .find_map(|entry| entry.usage.as_ref().and_then(|usage| usage.prompt_tokens));
        if let Some(prompt) = reported {
            self.warned_no_prompt = true;
            tracing::warn!(
                session = %self.key.session,
                prompt_tokens = %prompt,
                "ck-mc: session: the runner's conditions carry no last_prompt_tokens, though its steps report usage; no threshold can be reached"
            );
        }
    }

    /// Reserve the id before delivery: a crash after sending must not let a
    /// restarted process reuse an id the runner already accepted.
    /// The namespace keeps new ids distinct from persisted runner keys that
    /// used notice numbers or view versions instead of a counter.
    pub(super) fn next_reminder_id(&mut self, kind: &str) -> Option<String> {
        self.reminder_counter = self.reminder_counter.checked_add(1)?;
        if let Some(store) = &self.store {
            if let Err(error) = store.save(&self.key, &self.durable()) {
                tracing::warn!(%error, "ck-mc: session: saving the reminder identifier failed");
                return None;
            }
        }
        Some(format!("{kind}:counter:{}", self.reminder_counter))
    }

    /// After a pass at the execute threshold, a session with `ctx_keep` whose
    /// lanes freed (or lined up) less than `keep_min_recovery_percentage` of
    /// the usable window is asked, once per stay over the threshold, to call `ctx_keep`.
    /// The request goes as a notice message: the model has to act on it, and
    /// no tool result may come before the context runs out.
    pub(super) async fn ask_for_keep_if_short<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        freed: u64,
    ) {
        let usable = pass::usable_window(&self.conditions);
        // A setting of 100 asks on every such pass.
        let every_pass = settings.keep_min_recovery_percentage >= 100.0;
        if !self.features.ctx_keep
            || (self.keep_requested && !every_pass)
            || usable == 0
            || freed as f64 >= usable as f64 * settings.keep_min_recovery_percentage / 100.0
        {
            return;
        }
        let usage = pass::usage(&self.pressure()).unwrap_or(0.0) * 100.0;
        // One request per stay over the threshold, with a durable send id
        // independent of the view version that crossed it.
        let Some(send_id) = self.next_reminder_id(KEEP_KIND) else {
            return;
        };
        let request = self
            .reminder(
                client,
                send_id,
                crate::nudges::keep_request(usage, freed),
                KEEP_KIND,
            )
            .await;
        match client.send(&self.key, request).await {
            Ok(_) => self.keep_requested = true,
            Err(error) => tracing::warn!(
                session = %self.key.session,
                ?error,
                "ck-mc: session: session.send failed"
            ),
        }
    }

    /// Resolve delivery at send time through the runner-connection describe
    /// cache; Setup and reconnect can withdraw support between sends.
    pub(super) async fn reminder<C: RunnerClient>(
        &self,
        client: &C,
        send_id: String,
        template: TemplateUse,
        kind: &str,
    ) -> SendRequest {
        let cleared = client.turn_system_cleared(&self.key).await;
        SendRequest::template(
            send_id,
            &DeliveryOrder::new(crate::nudges::delivery(&template.id, cleared))
                .with_dedupe_key(kind)
                .with_template(template),
        )
    }

    /// The runner's soft budget is diagnostic only. Log existing counts at a
    /// crossing without walking or serializing the potentially large index.
    pub(super) fn log_window_budget(&mut self) {
        let flagged = self.conditions.window_over_budget == Some(true);
        if flagged && !self.window_over_budget {
            tracing::info!(
                session = %self.key.session,
                entry_count = %self.index.entries().len(),
                max_entries = ?self.limits.window_entries,
                max_bytes = ?self.limits.window_bytes,
                "ck-mc: session: window_over_budget (None means no bound stated)"
            );
            if self.limits.window_entries.is_none() && self.limits.window_bytes.is_none() {
                tracing::warn!(
                    session = %self.key.session,
                    "ck-mc: session: runner fault: window_over_budget without a stated window budget"
                );
            }
        }
        self.window_over_budget = flagged;
    }
}
