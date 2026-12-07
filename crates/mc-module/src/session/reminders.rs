//! The `ctx_reduce` and `ctx_keep` reminders a pass sends.

use super::*;
use crate::{client::ClientError, nudges};
use cortexkit_role_llm_runner::{
    errors,
    send::{delivered_as, states, SendReply},
    send_status::SendStatusRequest,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

const FALLBACK_INTERVAL: Duration = Duration::from_secs(3_600);
// The exact lifetime doesn't matter because a reminder that expired unread can be sent again when due.
const REMINDER_LIFETIME_MS: u64 = 30 * 60 * 1_000;
// Stay well below the shortest example ride deadline (1.5 s): a missed lookup only postpones a reminder.
const STATUS_BUDGET: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
enum Kind {
    Ordinary,
    Ceiling,
    Keep,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Ordinary, Self::Ceiling, Self::Keep];

    fn key(self) -> &'static str {
        match self {
            Self::Ordinary => nudges::REMINDER_KIND,
            Self::Ceiling => nudges::CEILING_KIND,
            Self::Keep => KEEP_KIND,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Fate {
    Unknown,
    Delivered,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ReminderSend {
    send_id: String,
    expires_at_ms: u64,
    fate: Fate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cadence_before_send: Option<nudges::Cadence>,
}

/// Send records and log rate limits survive the session being saved and reloaded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReminderRecords {
    #[serde(skip_serializing_if = "Option::is_none")]
    ordinary: Option<ReminderSend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ceiling: Option<ReminderSend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep: Option<ReminderSend>,
    failures_logged: u8,
    unsupported_logged: bool,
}

impl ReminderRecords {
    pub(crate) fn is_empty(&self) -> bool {
        self.ordinary.is_none()
            && self.ceiling.is_none()
            && self.keep.is_none()
            && self.failures_logged == 0
            && !self.unsupported_logged
    }

    fn slot(&mut self, kind: Kind) -> &mut Option<ReminderSend> {
        match kind {
            Kind::Ordinary => &mut self.ordinary,
            Kind::Ceiling => &mut self.ceiling,
            Kind::Keep => &mut self.keep,
        }
    }

    fn due(&self, now: u64) -> [Option<&ReminderSend>; 3] {
        [&self.ordinary, &self.ceiling, &self.keep].map(|record| {
            record
                .as_ref()
                .filter(|send| send.fate == Fate::Unknown && now >= send.expires_at_ms)
        })
    }
}

fn receipt_is_final(reply: &SendReply) -> bool {
    reply.delivered.as_ref().is_some_and(|receipt| {
        // The runner passed an `unknown` receipt's reminder on, so resending risks a duplicate.
        matches!(
            receipt.r#as.as_str(),
            delivered_as::STEP | delivered_as::TURN | delivered_as::UNKNOWN
        )
    })
}

enum Resolution {
    Delivered,
    Unread,
    Uncertain(&'static str),
}

fn resolve_status(result: Result<SendReply, ClientError>) -> Resolution {
    match result {
        Ok(reply) if receipt_is_final(&reply) => Resolution::Delivered,
        Ok(reply) => match reply.delivered.as_ref() {
            Some(receipt) if receipt.r#as == delivered_as::PENDING => Resolution::Unread,
            None if matches!(
                reply.state.as_str(),
                states::PENDING | states::EXPIRED | states::SUPERSEDED
            ) =>
            {
                Resolution::Unread
            }
            _ => Resolution::Uncertain("unknown reply"),
        },
        Err(error)
            if !error.outcome_unknown
                && matches!(
                    error.code.as_deref(),
                    Some(errors::UNKNOWN_SEND | errors::SEND_RETRACTED)
                ) =>
        {
            Resolution::Unread
        }
        Err(_) => Resolution::Uncertain("status call failed"),
    }
}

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
    /// Resolve all due sends after publishing the view, before either reminder decision.
    pub(super) async fn resolve_expired_reminders<C: RunnerClient>(&mut self, client: &C) {
        let due = self.reminder_records.due(crate::clock_note::now_ms());
        if due.iter().all(Option::is_none) {
            return;
        }
        let deadline = Instant::now() + STATUS_BUDGET;
        match timeout_at(deadline, client.send_status_available(&self.key)).await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                if !self.reminder_records.unsupported_logged {
                    self.reminder_records.unsupported_logged = true;
                    tracing::info!(
                        session = %self.key.session,
                        "ck-mc: session: an expired reminder cannot be sent again because the runner does not declare send_status"
                    );
                }
                return;
            }
            unknown => {
                let reason = if unknown.is_err() {
                    "lookup timed out"
                } else {
                    "runner discovery failed"
                };
                let due = due.map(|record| record.is_some());
                for (kind, due) in Kind::ALL.into_iter().zip(due) {
                    if due {
                        self.log_status_miss(kind, reason);
                    }
                }
                return;
            }
        }
        let lookup = |record: Option<&ReminderSend>| {
            let request = record.map(|send| SendStatusRequest::new(send.send_id.clone()));
            let key = &self.key;
            async move {
                let request = request?;
                Some(
                    match timeout_at(deadline, client.send_status(key, request)).await {
                        Ok(result) => resolve_status(result),
                        Err(_) => Resolution::Uncertain("lookup timed out"),
                    },
                )
            }
        };
        let [ordinary, ceiling, keep] = due;
        let (ordinary, ceiling, keep) =
            tokio::join!(lookup(ordinary), lookup(ceiling), lookup(keep));
        for (kind, resolution) in Kind::ALL.into_iter().zip([ordinary, ceiling, keep]) {
            match resolution {
                Some(Resolution::Delivered) => {
                    self.reminder_records.slot(kind).as_mut().unwrap().fate = Fate::Delivered;
                }
                Some(Resolution::Unread) => {
                    let record = self.reminder_records.slot(kind).take().unwrap();
                    match kind {
                        Kind::Ordinary => {
                            if let Some(cadence) = record.cadence_before_send {
                                self.nudges.restore_cadence(cadence);
                            }
                        }
                        Kind::Ceiling => self.nudges.ceiling_sent = false,
                        Kind::Keep => self.keep_requested = false,
                    }
                }
                Some(Resolution::Uncertain(reason)) => self.log_status_miss(kind, reason),
                None => {}
            }
        }
    }

    fn log_status_miss(&mut self, kind: Kind, reason: &str) {
        let bit = 1 << kind as u8;
        if self.reminder_records.failures_logged & bit == 0 {
            self.reminder_records.failures_logged |= bit;
            tracing::info!(
                session = %self.key.session,
                kind = kind.key(),
                reason,
                "ck-mc: session: reminder delivery status is unknown; will check again on a later pass"
            );
        }
    }

    fn record_reminder(
        &mut self,
        kind: Kind,
        send_id: String,
        expires_at_ms: u64,
        reply: &SendReply,
        cadence_before_send: Option<nudges::Cadence>,
    ) {
        let fate = if receipt_is_final(reply) {
            Fate::Delivered
        } else {
            Fate::Unknown
        };
        *self.reminder_records.slot(kind) = Some(ReminderSend {
            send_id,
            expires_at_ms,
            fate,
            cadence_before_send,
        });
    }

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
        let cadence_before_send = self.nudges.cadence();
        let reminders = self.nudges.decide(&measurement, rebuilt, turns, cut_moved);
        let sends = [
            (
                reminders.tool_result,
                Kind::Ordinary,
                Some(cadence_before_send),
            ),
            (reminders.ceiling, Kind::Ceiling, None),
        ];
        for (template_kind, kind, cadence) in sends {
            let Some(template_kind) = template_kind else {
                continue;
            };
            if self
                .send_reduce_reminder(client, &measurement, template_kind, kind, cadence)
                .await
                && matches!(kind, Kind::Ceiling)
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
        kind: Kind,
        cadence: Option<nudges::Cadence>,
    ) -> bool {
        let mut v1 = self.reduce_reminder_plan.use_v1(Instant::now());
        loop {
            let Some(send_id) = self.next_reminder_id(kind.key()) else {
                return false;
            };
            let template = if v1 {
                nudges::reminder_v1(template_kind, measurement)
            } else {
                nudges::reminder(template_kind, measurement)
            };
            let (request, expires_at_ms) = self
                .reminder(client, send_id.clone(), template, kind.key())
                .await;
            let error = match client.send(&self.key, request).await {
                Ok(reply) => {
                    self.record_reminder(kind, send_id, expires_at_ms, &reply, cadence);
                    return true;
                }
                Err(error) => error,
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
        let (request, expires_at_ms) = self
            .reminder(
                client,
                send_id.clone(),
                crate::nudges::keep_request(usage, freed),
                KEEP_KIND,
            )
            .await;
        match client.send(&self.key, request).await {
            Ok(reply) => {
                self.keep_requested = true;
                self.record_reminder(Kind::Keep, send_id, expires_at_ms, &reply, None);
            }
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
    ) -> (SendRequest, u64) {
        let cleared = client.turn_system_cleared(&self.key).await;
        let expires_at_ms = crate::clock_note::now_ms().saturating_add(REMINDER_LIFETIME_MS);
        let request = SendRequest::template(
            send_id,
            &DeliveryOrder::new(crate::nudges::delivery(&template.id, cleared))
                .with_dedupe_key(kind)
                .with_expires_at_ms(expires_at_ms)
                .with_template(template),
        );
        (request, expires_at_ms)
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
