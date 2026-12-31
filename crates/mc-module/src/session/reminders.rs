//! The `ctx_reduce` and `ctx_keep` reminders a pass sends.

use super::*;
use crate::{
    client::{ClientError, OUTCOME_UNKNOWN},
    nudges,
};
use cortexkit_role_llm_runner::{
    delivery_order::Mode,
    errors,
    retract::{RetractReply, RetractRequest},
    send::{delivered_as, states, SendReply, REASON_HOST_REFUSED},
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
const MAX_UNKNOWN_CHECKS: u8 = 3;

#[cfg(test)]
#[path = "reminders_personal_tests.rs"]
mod personal_tests;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum Kind {
    Ordinary,
    Ceiling,
    Keep,
}

/// The kinds the runner has no way to deliver on this chat's harness. Some
/// harnesses take a message only between turns, and a reminder that arrives
/// after the turn is of no use. Each kind is tried once per Setup, since a
/// new Setup can follow a runner that delivers more.
pub(super) type Undeliverable = BTreeSet<Kind>;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cadence_after_send: Option<nudges::Cadence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check_again_at_ms: Option<u64>,
    #[serde(default)]
    unknown_checks: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ride_only: Option<RideOnly>,
}

impl ReminderSend {
    fn counter(&self) -> u64 {
        self.send_id
            .rsplit_once(":counter:")
            .and_then(|(_, counter)| counter.parse().ok())
            .unwrap_or(0)
    }
}

/// A send that only lands in a running turn. It is withdrawn when the turn
/// ends: until the next one it would wait for nothing, and a runner refuses to
/// move a chat with a waiting send, for as long as the send may live.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RideOnly {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submission_id: Option<String>,
}

impl RideOnly {
    fn for_modes(modes: &[Mode]) -> Option<Self> {
        // Only this mode starts a turn by itself.
        (!modes.is_empty() && !modes.contains(&Mode::IdleStart)).then(Self::default)
    }

    fn record_reply(record: &mut Option<Self>, reply: &SendReply) {
        if reply.state == states::PENDING {
            if let Some(record) = record {
                record.submission_id.clone_from(&reply.submission_id);
            }
        } else {
            *record = None;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ClockSend {
    send_id: String,
    expires_at_ms: u64,
    sent_at_ms: u64,
    last_sent_before: Option<u64>,
    ride_only: RideOnly,
}

/// Send records survive the session being saved and reloaded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReminderRecords {
    #[serde(skip_serializing_if = "Option::is_none")]
    ordinary: Option<ReminderSend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ceiling: Option<ReminderSend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep: Option<ReminderSend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clock: Option<ClockSend>,
}

impl ReminderRecords {
    pub(crate) fn is_empty(&self) -> bool {
        self.ordinary.is_none()
            && self.ceiling.is_none()
            && self.keep.is_none()
            && self.clock.is_none()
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
            record.as_ref().filter(|send| {
                send.fate == Fate::Unknown
                    && now >= send.expires_at_ms
                    && send.check_again_at_ms.is_none_or(|retry| now >= retry)
            })
        })
    }

    fn rewind(&mut self, kind: Kind, nudges: &mut nudges::State, keep_requested: &mut bool) {
        let record = self.slot(kind).take().expect("the reminder was recorded");
        match kind {
            Kind::Ordinary => {}
            Kind::Ceiling => nudges.ceiling_sent = false,
            Kind::Keep => *keep_requested = false,
        }
        // A later rebuild or pass can advance the cadence independently of this send.
        if record.cadence_after_send == Some(nudges.cadence()) {
            if let Some(cadence) = record.cadence_before_send {
                nudges.restore_cadence(cadence);
            }
        }
    }
}

enum Withdrawn {
    Retracted,
    NotPending,
}

async fn withdraw<C: RunnerClient>(
    client: &C,
    key: &SessionRef,
    send_id: &str,
    record: &RideOnly,
) -> Result<Withdrawn, ClientError> {
    let status = client
        .send_status(key, SendStatusRequest::new(send_id))
        .await;
    let reply = match status {
        Ok(reply) if reply.state == states::PENDING => reply,
        Ok(_) => return Ok(Withdrawn::NotPending),
        Err(error)
            if !error.outcome_unknown
                && matches!(
                    error.code.as_deref(),
                    Some(errors::UNKNOWN_SEND | errors::SEND_RETRACTED | OUTCOME_UNKNOWN)
                ) =>
        {
            return Ok(Withdrawn::NotPending)
        }
        Err(error) => return Err(error),
    };
    let submission_id = reply
        .submission_id
        .or_else(|| record.submission_id.clone())
        .ok_or_else(|| ClientError::new("pending send had no submission_id"))?;
    match client
        .retract_own_send(key, RetractRequest::new(submission_id))
        .await?
    {
        RetractReply::Retracted => Ok(Withdrawn::Retracted),
        RetractReply::AlreadyStarted | RetractReply::NotPending => Ok(Withdrawn::NotPending),
        _ => Err(ClientError::new("unrecognized session.retract reply")),
    }
}

impl ReminderRecords {
    fn ride_sends(&self) -> impl Iterator<Item = (Option<Kind>, &str, &RideOnly)> {
        [
            (&self.ordinary, Kind::Ordinary),
            (&self.ceiling, Kind::Ceiling),
            (&self.keep, Kind::Keep),
        ]
        .into_iter()
        .filter_map(|(record, kind)| {
            let record = record.as_ref()?;
            Some((
                Some(kind),
                record.send_id.as_str(),
                record.ride_only.as_ref()?,
            ))
        })
        .chain(
            self.clock
                .iter()
                .map(|record| (None, record.send_id.as_str(), &record.ride_only)),
        )
    }

    pub(crate) fn has_ride_sends(&self) -> bool {
        self.ride_sends().next().is_some()
    }

    fn has_unexpired_ride_sends(&self, now: u64) -> bool {
        [&self.ordinary, &self.ceiling, &self.keep]
            .into_iter()
            .flatten()
            .any(|record| record.ride_only.is_some() && now < record.expires_at_ms)
            || self
                .clock
                .as_ref()
                .is_some_and(|record| now < record.expires_at_ms)
    }

    pub(crate) async fn retract_idle_sends<C: RunnerClient>(
        &mut self,
        client: &C,
        key: &SessionRef,
        clock: &mut crate::clock_note::State,
        nudges: &mut nudges::State,
        keep_requested: &mut bool,
    ) -> bool {
        if !self.has_ride_sends() {
            return false;
        }
        let deadline = Instant::now() + STATUS_BUDGET;
        if !matches!(
            timeout_at(deadline, client.send_status_available(key)).await,
            Ok(Some(true))
        ) {
            return false;
        }
        let candidates = self.ride_sends().map(|(kind, id, ride)| async move {
            let result = timeout_at(deadline, withdraw(client, key, id, ride))
                .await
                .unwrap_or_else(|_| Err(ClientError::unanswered("withdrawal timed out")));
            if let Err(error) = &result {
                tracing::warn!(
                    runner = %key.runner, harness = %key.harness, session = %key.session,
                    send_id = id, ?error, "ck-mc: session: could not retract an idle tool-result send"
                );
            }
            (kind, result)
        });
        let mut outcomes = futures_util::future::join_all(candidates).await;
        // Rewind the newest reminder first, in case it advanced the cadence of an older one.
        outcomes.sort_by_key(|(kind, _)| {
            std::cmp::Reverse(
                kind.and_then(|kind| self.slot(kind).as_ref().map(ReminderSend::counter)),
            )
        });
        let (mut retracted, mut not_pending) = (0, 0);
        for (kind, result) in outcomes {
            match (kind, result) {
                (Some(kind), Ok(Withdrawn::Retracted)) => {
                    self.rewind(kind, nudges, keep_requested);
                    retracted += 1;
                }
                (None, Ok(Withdrawn::Retracted)) => {
                    let record = self.clock.take().expect("the clock note was recorded");
                    if clock.last_sent_ms == Some(record.sent_at_ms) {
                        clock.last_sent_ms = record.last_sent_before;
                    }
                    retracted += 1;
                }
                (Some(kind), Ok(Withdrawn::NotPending)) => {
                    self.slot(kind)
                        .as_mut()
                        .expect("the reminder was recorded")
                        .ride_only = None;
                    not_pending += 1;
                }
                (None, Ok(Withdrawn::NotPending)) => {
                    self.clock = None;
                    not_pending += 1;
                }
                (_, Err(_)) => {}
            }
        }
        tracing::info!(
            runner = %key.runner, harness = %key.harness, session = %key.session,
            retracted, already_delivered_or_unknown = not_pending,
            "ck-mc: session: checked queued tool-result sends on an idle chat"
        );
        retracted + not_pending > 0
    }
}

/// Rate-limit diagnostics for the current connection without saving the limits across restarts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct StatusLog {
    epoch: u64,
    failures: u8,
    unsupported: u8,
}

impl StatusLog {
    fn first(&mut self, epoch: u64, kind: Kind, unsupported: bool) -> bool {
        if self.epoch != epoch {
            *self = Self {
                epoch,
                ..Self::default()
            };
        }
        let bits = if unsupported {
            &mut self.unsupported
        } else {
            &mut self.failures
        };
        let bit = 1 << kind as u8;
        let first = *bits & bit == 0;
        *bits |= bit;
        first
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

/// Whether this answer ends the wait for a reminder.
#[cfg(test)]
pub(crate) fn settles_a_reminder(reply: &SendReply) -> bool {
    matches!(reply_resolution(reply), Resolution::Final)
}

enum Resolution {
    Final,
    Unread,
    Uncertain(&'static str),
}

fn resolve_status(result: Result<SendReply, ClientError>) -> Resolution {
    match result {
        Ok(reply) => reply_resolution(&reply),
        Err(error)
            if !error.outcome_unknown && error.code.as_deref() == Some(errors::UNKNOWN_SEND) =>
        {
            Resolution::Unread
        }
        // Retraction is an explicit decision, not a reason to try the reminder again.
        // One whose fate nobody can tell any more may have arrived.
        Err(error)
            if !error.outcome_unknown
                && matches!(
                    error.code.as_deref(),
                    Some(errors::SEND_RETRACTED | OUTCOME_UNKNOWN)
                ) =>
        {
            Resolution::Final
        }
        Err(_) => Resolution::Uncertain("status call failed"),
    }
}

fn reply_resolution(reply: &SendReply) -> Resolution {
    if receipt_is_final(reply) {
        return Resolution::Final;
    }
    if reply.delivered.is_none() {
        match reply.state.as_str() {
            states::EXPIRED | states::SUPERSEDED | states::TEMPLATE_PART_GONE => {
                return Resolution::Unread
            }
            states::NOT_DELIVERED => match reply.reason.as_deref() {
                Some(REASON_HOST_REFUSED) => return Resolution::Final,
                Some(_) => return Resolution::Unread,
                None => {}
            },
            _ => {}
        }
    }
    // Even past the module's deadline, a runner that answers pending may still deliver the send.
    Resolution::Uncertain("unknown reply")
}

/// A runner's plan can outlive a module build, but Setup can also replace it.
/// Keep the observation in memory, separate from the durable reminder cadence.
#[derive(Clone, Debug, Default)]
pub(super) struct ReduceReminderPlan {
    v2_until: Option<Instant>,
    v1_until: Option<Instant>,
    last_logged: Option<Instant>,
}

impl ReduceReminderPlan {
    pub(super) fn setup(&mut self) {
        self.v2_until = None;
        self.v1_until = None;
    }

    fn use_v1(&self, now: Instant) -> bool {
        self.v1_until.is_some_and(|until| now < until)
    }

    fn use_v2(&self, now: Instant) -> bool {
        !self.use_v1(now) && self.v2_until.is_some_and(|until| now < until)
    }

    /// Also decide whether to log; Setup does not reset the log's rate limit.
    fn refused_v3(&mut self, now: Instant) -> bool {
        self.v2_until = Some(now + FALLBACK_INTERVAL);
        if self
            .last_logged
            .is_some_and(|last| now - last < FALLBACK_INTERVAL)
        {
            return false;
        }
        self.last_logged = Some(now);
        true
    }

    /// A v2 template refusal after falling back to v2: remember v1 the same way.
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
    pub(crate) fn has_unexpired_ride_sends(&self) -> bool {
        self.reminder_records
            .has_unexpired_ride_sends(crate::clock_note::now_ms())
    }

    pub(crate) async fn retract_idle_sends<C: RunnerClient>(&mut self, client: &C) -> bool {
        self.reminder_records
            .retract_idle_sends(
                client,
                &self.key,
                &mut self.clock_note,
                &mut self.nudges,
                &mut self.keep_requested,
            )
            .await
    }

    /// Resolve all due sends after publishing the view, before either reminder decision.
    pub(super) async fn resolve_expired_reminders<C: RunnerClient>(&mut self, client: &C) {
        let now = crate::clock_note::now_ms();
        let due = self.reminder_records.due(now);
        if due.iter().all(Option::is_none) {
            return;
        }
        let deadline = Instant::now() + STATUS_BUDGET;
        match timeout_at(deadline, client.send_status_available(&self.key)).await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                let epoch = client.runner_connection_epoch();
                let due = due.map(|record| record.is_some());
                for (kind, due) in Kind::ALL.into_iter().zip(due) {
                    if due && self.reminder_status_log.first(epoch, kind, true) {
                        tracing::info!(
                            session = %self.key.session,
                            kind = kind.key(),
                            "ck-mc: session: an expired reminder cannot be sent again because the runner does not declare send_status"
                        );
                    }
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
                let epoch = client.runner_connection_epoch();
                for (kind, due) in Kind::ALL.into_iter().zip(due) {
                    if due {
                        self.settle_status(kind, Resolution::Uncertain(reason), now, epoch);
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
        let epoch = client.runner_connection_epoch();
        let mut outcomes = [
            (Kind::Ordinary, ordinary),
            (Kind::Ceiling, ceiling),
            (Kind::Keep, keep),
        ];
        // A newer unread send can have advanced the cadence left by an older unread send.
        outcomes.sort_by_key(|(kind, _)| {
            std::cmp::Reverse(
                self.reminder_records
                    .slot(*kind)
                    .as_ref()
                    .map(ReminderSend::counter),
            )
        });
        for (kind, resolution) in outcomes {
            if let Some(resolution) = resolution {
                self.settle_status(kind, resolution, now, epoch);
            }
        }
    }

    fn settle_status(&mut self, kind: Kind, resolution: Resolution, now: u64, epoch: u64) {
        let slot = self.reminder_records.slot(kind);
        match resolution {
            Resolution::Final => slot.as_mut().unwrap().fate = Fate::Delivered,
            Resolution::Unread => {
                self.reminder_records
                    .rewind(kind, &mut self.nudges, &mut self.keep_requested)
            }
            Resolution::Uncertain(reason) => {
                let record = slot.as_mut().unwrap();
                record.unknown_checks = record.unknown_checks.saturating_add(1);
                if record.unknown_checks >= MAX_UNKNOWN_CHECKS {
                    record.fate = Fate::Delivered;
                    record.check_again_at_ms = None;
                } else {
                    record.check_again_at_ms = Some(now.saturating_add(REMINDER_LIFETIME_MS));
                }
                if self.reminder_status_log.first(epoch, kind, false) {
                    tracing::info!(
                        session = %self.key.session,
                        kind = kind.key(),
                        reason,
                        "ck-mc: session: reminder delivery status is unknown"
                    );
                }
            }
        }
    }

    fn set_reminder_latch(&mut self, kind: Kind, sent: bool) -> bool {
        match kind {
            Kind::Ordinary => false,
            Kind::Ceiling => std::mem::replace(&mut self.nudges.ceiling_sent, sent),
            Kind::Keep => std::mem::replace(&mut self.keep_requested, sent),
        }
    }

    /// Keep a durable record before dispatch so a lost reply or a restart can still be resolved.
    async fn send_reminder<C: RunnerClient>(
        &mut self,
        client: &C,
        kind: Kind,
        template: TemplateUse,
        cadence: Option<(nudges::Cadence, nudges::Cadence)>,
    ) -> Option<Result<(), ClientError>> {
        if self.undeliverable_reminders.contains(&kind) {
            return None;
        }
        let send_id = self.reserve_reminder_id(kind.key())?;
        let (request, expires_at_ms) = self
            .reminder(client, send_id.clone(), template, kind.key())
            .await;
        if self.personal()
            && request
                .delivery_order()
                .ok()
                .flatten()
                .is_none_or(|order| order.modes.is_empty())
        {
            return None;
        }
        let ride_only = request
            .delivery_order()
            .ok()
            .flatten()
            .and_then(|order| RideOnly::for_modes(&order.modes))
            // Only workers, readers and quick sessions are asked to keep
            // something, and none of them moves to another computer. In
            // turns without a tool call the request would never arrive if
            // each turn's end took it back.
            .filter(|_| kind != Kind::Keep);
        let previous = self.reminder_records.slot(kind).replace(ReminderSend {
            send_id,
            expires_at_ms,
            fate: Fate::Unknown,
            cadence_before_send: cadence.map(|(before, _)| before),
            cadence_after_send: cadence.map(|(_, after)| after),
            check_again_at_ms: None,
            unknown_checks: 0,
            ride_only,
        });
        let previous_latch = self.set_reminder_latch(kind, true);
        if !self.save_reminder_state() {
            *self.reminder_records.slot(kind) = previous;
            self.set_reminder_latch(kind, previous_latch);
            return None;
        }
        Some(match client.send(&self.key, request).await {
            Ok(reply) => {
                let record = self.reminder_records.slot(kind).as_mut().unwrap();
                RideOnly::record_reply(&mut record.ride_only, &reply);
                if matches!(reply_resolution(&reply), Resolution::Final) {
                    record.fate = Fate::Delivered;
                }
                Ok(())
            }
            Err(error) if error.code.as_deref() == Some(OUTCOME_UNKNOWN) => {
                // The reminder may already have been delivered. Keep its cadence and
                // latch, but stop asking the runner for a receipt it can no longer give.
                let record = self.reminder_records.slot(kind).as_mut().unwrap();
                record.fate = Fate::Delivered;
                record.ride_only = None;
                self.save_reminder_state();
                Err(error)
            }
            Err(error) => {
                if !error.outcome_unknown {
                    // This send could not have replaced the runner's previous reminder.
                    *self.reminder_records.slot(kind) = previous;
                    self.set_reminder_latch(kind, previous_latch);
                    self.save_reminder_state();
                }
                if error.code.as_deref() == Some(errors::DELIVERY_UNSUPPORTED) {
                    self.undeliverable_reminders.insert(kind);
                    tracing::info!(
                        session = %self.key.session,
                        ?kind,
                        "ck-mc: session: this chat's harness takes no reminder during a turn; none of this kind is sent until the next Setup"
                    );
                    return None;
                }
                Err(error)
            }
        })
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
        // Setup does not carry the plan's tools. A quick chat relies on the
        // automatic lanes and its required keep tool, not stamping reminders.
        if self.preset.clean_slate() || self.index.entries().is_empty() {
            return;
        }
        let edited = self.edited(self.cut);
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
        // A published summary may be waiting for a rebuild to move the cut.
        // Its raw messages still take up space, but there is no need to stamp them.
        let covered_through = self.cut.max(self.summarized_through());
        let measurement = nudges::measure(&context, protected_from, &self.queued, covered_through);
        let turns = self.pruned_turns + nudges::person_turns(self.index.entries());
        let before = self.nudges.cadence();
        let reminders = self.nudges.decide(&measurement, rebuilt, turns, cut_moved);
        let after = self.nudges.cadence();
        // A ceiling send can advance the same cadence by displacing the ordinary reminder.
        let cadence = (before != after).then_some((before, after));
        let sends = [
            (reminders.tool_result, Kind::Ordinary),
            (reminders.ceiling, Kind::Ceiling),
        ];
        for (template_kind, kind) in sends {
            if let Some(template_kind) = template_kind {
                self.send_reduce_reminder(client, &measurement, template_kind, kind, cadence)
                    .await;
            }
        }
    }

    async fn send_reduce_reminder<C: RunnerClient>(
        &mut self,
        client: &C,
        measurement: &nudges::Measurement,
        template_kind: &str,
        kind: Kind,
        cadence: Option<(nudges::Cadence, nudges::Cadence)>,
    ) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Version {
            V3,
            V2,
            V1,
        }
        let now = Instant::now();
        let mut version = if self.reduce_reminder_plan.use_v1(now) {
            Version::V1
        } else if self.reduce_reminder_plan.use_v2(now) {
            Version::V2
        } else {
            Version::V3
        };
        loop {
            let template = match version {
                Version::V3 => nudges::reminder(template_kind, measurement),
                Version::V2 => nudges::reminder_v2(template_kind, measurement),
                Version::V1 => nudges::reminder_v1(template_kind, measurement),
            };
            let Some(Err(error)) = self.send_reminder(client, kind, template, cadence).await else {
                return;
            };
            if !refused_template(&error) {
                tracing::warn!(
                    session = %self.key.session,
                    ?error,
                    "ck-mc: session: session.send failed"
                );
                return;
            }
            match version {
                Version::V3 => {
                    if self.reduce_reminder_plan.refused_v3(Instant::now()) {
                        tracing::info!(
                            session = %self.key.session,
                            "ck-mc: session: the runner's plan predates this build's reminder templates; sending the earlier form"
                        );
                    }
                    version = Version::V2;
                }
                Version::V2 => {
                    if self.reduce_reminder_plan.refused_v2(Instant::now()) {
                        tracing::info!(
                            session = %self.key.session,
                            "ck-mc: session: the runner's plan predates this build's reminder templates; sending the earlier form"
                        );
                    }
                    version = Version::V1;
                }
                Version::V1 => {
                    tracing::warn!(
                        session = %self.key.session,
                        ?error,
                        "ck-mc: session: session.send failed"
                    );
                    return;
                }
            }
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

    /// Reserve the clock-note id and record tool-result-only sends before dispatch.
    /// If the send reply is lost, the runner can still find it by `send_id`.
    pub(super) async fn dispatch_clock_note<C: RunnerClient>(
        &mut self,
        client: &C,
        mut modes: Vec<Mode>,
        now_ms: u64,
        expires_at_ms: u64,
    ) -> Option<Result<SendReply, ClientError>> {
        self.keep_ride_modes(&mut modes);
        if modes.is_empty() && self.personal() {
            return None;
        }
        let send_id = self.reserve_reminder_id(crate::clock_note::KIND)?;
        let tracked = RideOnly::for_modes(&modes).map(|ride_only| ClockSend {
            send_id: send_id.clone(),
            expires_at_ms,
            sent_at_ms: now_ms,
            last_sent_before: self.clock_note.last_sent_ms,
            ride_only,
        });
        let previous = self.reminder_records.clock.clone();
        let track = tracked.is_some();
        if track {
            self.reminder_records.clock = tracked;
        }
        if !self.save_reminder_state() {
            self.reminder_records.clock = previous;
            return None;
        }
        let request = SendRequest::template(
            send_id,
            &DeliveryOrder::new(modes)
                .with_dedupe_key(crate::clock_note::KIND)
                .with_expires_at_ms(expires_at_ms)
                .with_template(crate::clock_note::note(now_ms)),
        );
        let result = client.send(&self.key, request).await;
        match &result {
            Ok(reply) if reply.state == states::PENDING && track => {
                if let Some(record) = &mut self.reminder_records.clock {
                    record
                        .ride_only
                        .submission_id
                        .clone_from(&reply.submission_id);
                }
            }
            Ok(_) => self.reminder_records.clock = None,
            Err(error) if error.code.as_deref() == Some(OUTCOME_UNKNOWN) => {
                self.reminder_records.clock = None;
            }
            Err(error) if !error.outcome_unknown => self.reminder_records.clock = previous,
            Err(_) => {}
        }
        Some(result)
    }

    /// The runner refuses an id it has seen with another message, and takes
    /// one with the same message for a repeat, which it doesn't deliver. An
    /// older copy of this store can come back while the runner keeps its own,
    /// as when an update is undone. So the number is never below the current
    /// time: no count of sends ever gets there first.
    /// The namespace separates it from old ids based on notices or views.
    fn reserve_reminder_id(&mut self, kind: &str) -> Option<String> {
        let next = self.reminder_counter.checked_add(1)?;
        self.reminder_counter = next.max(crate::wall_clock::now_ms());
        Some(format!("{kind}:counter:{}", self.reminder_counter))
    }

    fn save_reminder_state(&self) -> bool {
        if let Some(store) = &self.store {
            if let Err(error) = store.save(&self.key, &self.durable()) {
                tracing::warn!(%error, "ck-mc: session: saving the reminder identifier failed");
                return false;
            }
        }
        true
    }

    pub(super) fn keep_due_after_pass(
        &self,
        settings: &Settings,
        usable: u64,
        freed: u64,
    ) -> Option<u64> {
        let percent = settings.keep_min_recovery_percentage;
        (self.features.ctx_keep
            && usable > 0
            && (percent >= 100.0 || (freed as f64) < usable as f64 * percent / 100.0))
            .then_some(freed)
    }

    /// Ask once per stay, using the relief recorded by its pressure pass.
    /// The request goes as a notice message: the model has to act on it, and
    /// no tool result may come before the context runs out.
    pub(super) async fn ask_for_keep<C: RunnerClient>(&mut self, client: &C, freed: u64) {
        if self.keep_requested || !self.features.ctx_keep {
            return;
        }
        let usage = pass::usage(&self.pressure()).unwrap_or(0.0) * 100.0;
        if let Some(Err(error)) = self
            .send_reminder(client, Kind::Keep, nudges::keep_request(usage, freed), None)
            .await
        {
            tracing::warn!(
                session = %self.key.session,
                ?error,
                "ck-mc: session: session.send failed"
            );
        }
    }

    #[cfg(test)]
    pub(super) async fn ask_for_keep_if_short<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        freed: u64,
    ) {
        let usable = pass::usable_window(&self.conditions);
        if let Some(freed) = self.keep_due_after_pass(settings, usable, freed) {
            self.ask_for_keep(client, freed).await;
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
        let mut modes = crate::nudges::delivery(&template.id, cleared);
        self.keep_ride_modes(&mut modes);
        let request = SendRequest::template(
            send_id,
            &DeliveryOrder::new(modes)
                .with_dedupe_key(kind)
                .with_expires_at_ms(expires_at_ms)
                .with_template(template),
        );
        (request, expires_at_ms)
    }

    fn keep_ride_modes(&self, modes: &mut Vec<Mode>) {
        if self.personal() {
            // A reminder may wait for a request the app would send anyway.
            // An unsupported delivery has no fallback that starts a turn.
            modes.retain(|mode| {
                matches!(
                    mode,
                    Mode::ToolResult | Mode::Steer | Mode::TurnSystem | Mode::TurnSystemCleared
                )
            });
        }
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
