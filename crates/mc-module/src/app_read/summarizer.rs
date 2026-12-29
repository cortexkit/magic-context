use super::*;
use crate::causes;
use crate::session::wrapup_retry::Retry;
use crate::summary::account_wait::{Party, SpendHold};
use crate::summary::no_model::NoModel;
use rusqlite::OptionalExtension;
use std::time::{Duration, Instant};

const RETENTION_MS: i64 = 10 * 60 * 1000;
const COLD_LIMIT: usize = 512;
const PAUSE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// A compact checkpoint, independent of the app's transcript projection.
/// An in-flight attempt and account waits still belong to the live worker.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    pub(crate) unsummarized_messages: Option<u64>,
    pub(crate) unsummarized_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) paused: bool,
    // Older checkpoints used a transcript-clock deadline as the pause flag.
    #[serde(default, skip_serializing, rename = "pause_until_ms")]
    pub(crate) legacy_pause: Option<i64>,
    pub(crate) wrapup: Option<Wrapup>,
    // Left out while there is none, so a checkpoint without it keeps its
    // bytes; an older build ignores the member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) no_model: Option<NoModel>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) owner_way_missing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Wrapup {
    pub(crate) started_ms: i64,
    pub(crate) from: u64,
    pub(crate) total_messages: u64,
    pub(crate) done_messages: u64,
    pub(crate) runs_done: u64,
    end: Option<End>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Ending {
    Finished { through_message_id: String },
    HistoryChanged,
    SummarizerOff,
    BackupRestored,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct End {
    kind: Ending,
    at_ms: i64,
    expires_ms: Option<i64>,
}

impl Wrapup {
    pub(crate) fn new(started_ms: i64, from: u64, total_messages: u64) -> Self {
        Self {
            started_ms,
            from,
            total_messages,
            done_messages: 0,
            runs_done: 0,
            end: None,
        }
    }

    pub(crate) fn end(&mut self, kind: Ending, at_ms: i64) {
        self.end = Some(End {
            kind,
            at_ms,
            expires_ms: None,
        });
    }

    pub(crate) fn pre_user(&mut self, now: i64) -> bool {
        let Some(end) = &mut self.end else {
            return false;
        };
        if end.expires_ms.is_some() || now < end.at_ms {
            return false;
        }
        end.expires_ms = Some(now.max(end.at_ms.saturating_add(RETENTION_MS)));
        true
    }

    fn expires_ms(&self) -> Option<i64> {
        self.end.as_ref()?.expires_ms
    }

    fn row(&self) -> Value {
        let mut row = json!({
            "started_ms": self.started_ms,
            "total_messages": self.total_messages,
            "done_messages": self.done_messages,
            "runs_done": self.runs_done,
        });
        if let Some(end) = &self.end {
            row["ended_ms"] = json!(end.at_ms);
            match &end.kind {
                Ending::Finished { through_message_id } => {
                    row["ended"] = json!("finished");
                    row["through_message_id"] = json!(through_message_id);
                }
                Ending::HistoryChanged => {
                    row["ended"] = json!("stopped");
                    row["reason"] = json!("history_changed");
                }
                Ending::SummarizerOff => {
                    row["ended"] = json!("stopped");
                    row["reason"] = json!("summarizer_off");
                }
                Ending::BackupRestored => {
                    row["ended"] = json!("stopped");
                    row["reason"] = json!(crate::restore::WRAPUP_STOP_REASON);
                }
            }
        }
        row
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Projection {
    pub(crate) saved: Saved,
    pub(crate) failure_at_ms: Option<i64>,
    pub(crate) hide_counts: bool,
    pub(crate) running: bool,
    pub(crate) wait: Option<(Party, i64)>,
    /// The spending limit behind an account `wait`, which then ends with it.
    pub(crate) spend_limit: Option<SpendHold>,
    /// The ten-minute hold after a summary's earlier spending approval no
    /// longer covered it. While in the future the row is `paused` with the
    /// placement cause and this time as `until_ms`.
    pub(crate) placement_hold_until_ms: Option<i64>,
    pub(crate) retry: Option<Retry>,
    pub(crate) timer_live: bool,
}

impl Projection {
    fn wrapup(&self, now: i64) -> Option<&Wrapup> {
        self.saved
            .wrapup
            .as_ref()
            .filter(|wrapup| wrapup.expires_ms().is_none_or(|expires| now < expires))
    }

    fn wait(&self, now: i64) -> Option<(Party, i64)> {
        self.wait
            .filter(|(party, until)| !self.running && (*party == Party::Person || now < *until))
    }

    fn placement_hold(&self, now: i64) -> Option<i64> {
        self.placement_hold_until_ms.filter(|until| now < *until)
    }

    fn deadline(&self, now: i64) -> Option<i64> {
        let wait = self.wait(now);
        wait
            // The time of the next scheduled retry says nothing about whether
            // a person has signed in, so a person wait gets no end time.
            .filter(|(party, until)| *party != Party::Person && *until != i64::MAX)
            .map(|(_, until)| until)
            .into_iter()
            .chain(
                (wait.is_none() && !self.running)
                    .then(|| self.retry_time(now))
                    .flatten(),
            )
            .chain(self.placement_hold(now))
            .chain(self.wrapup(now).and_then(Wrapup::expires_ms))
            .min()
    }

    fn retry_time(&self, now: i64) -> Option<i64> {
        self.timer_live.then_some(())?;
        self.retry.as_ref()?.next_attempt(now)
    }

    fn paused(&self, now: i64) -> bool {
        self.placement_hold(now).is_some()
            || crate::session::wrapup_retry::paused(
                self.saved.paused || self.saved.legacy_pause.is_some(),
                self.retry.as_ref(),
                now,
            )
    }

    pub(crate) fn is_idle(&self, now: i64) -> bool {
        !self.saved.owner_way_missing
            && !self.running
            && self.wait(now).is_none()
            && !self.paused(now)
    }

    fn watch_row(&self, now: i64) -> Value {
        let mut row = if self.saved.owner_way_missing {
            json!({"state":"paused", "cause": {
                "code":crate::personal::OWNER_WAY_MISSING,
                "message":"Summaries must run through the app that owns this chat."
            }})
        } else if self.running {
            json!({"state":"running"})
        } else if let Some(until_ms) = self.placement_hold(now) {
            // A changed spending approval is neither a person's limit nor a
            // lack of capacity: show the pause and the sentence in plain words.
            json!({
                "state": "paused",
                "until_ms": until_ms,
                "cause": {
                    "code": crate::summary::placement::CODE,
                    "message": crate::summary::placement::SUMMARY_MESSAGE,
                    "causes": causes::of_row(causes::summary_approval_changed(), &[]),
                },
            })
        } else if let Some((party, until)) = self.wait(now) {
            let mut row = match party {
                Party::Account if self.spend_limit.is_some() => {
                    json!({"state":"waiting","on":"spend_limit","until_ms":until})
                }
                Party::Account => json!({"state":"waiting","on":"account","until_ms":until}),
                Party::Person => json!({"state":"waiting","on":"person"}),
                // A hold lifted by Setup, not a timer, has no date to show.
                Party::Capacity if until == i64::MAX => json!({"state":"waiting","on":"capacity"}),
                Party::Capacity => json!({"state":"waiting","on":"capacity","until_ms":until}),
            };
            // The limit may not be reached at all, so an app must not say so.
            if self.spend_limit.is_some_and(|hold| hold.totals_unsynced) {
                row["cause"] = json!({
                    "code": "totals_unsynced",
                    "causes": causes::of_row(causes::summary_totals_missing(), &[]),
                });
            }
            // An account or a person is the whole reason of its wait.
            if let Some(no_model) = self
                .saved
                .no_model
                .as_ref()
                .filter(|no_model| party == Party::Capacity && no_model.waits)
            {
                row["cause"] = no_model.cause();
            }
            row
        } else if self.paused(now) {
            let mut row = json!({"state":"paused"});
            if let Some(at_ms) = self.retry_time(now) {
                row["until_ms"] = json!(at_ms);
            }
            if let Some(no_model) = &self.saved.no_model {
                row["cause"] = no_model.cause();
            }
            row
        } else {
            json!({"state":"idle"})
        };
        if let Some(messages) = self
            .saved
            .unsummarized_messages
            .filter(|_| !self.hide_counts)
        {
            row["unsummarized_messages"] = json!(messages);
        }
        if let Some(wrapup) = self.wrapup(now) {
            row["wrapup"] = wrapup.row();
        }
        row
    }

    pub(crate) fn row(&self, now: i64) -> Value {
        let mut row = self.watch_row(now);
        if let Some(tokens) = self.saved.unsummarized_tokens.filter(|_| !self.hide_counts) {
            row["unsummarized_tokens"] = json!(tokens);
        }
        json!({"summarizer":row})
    }

    fn log_pause(&self, key: &SessionRef, source: &str, now: i64) {
        let cause = if self.failure_at_ms.is_some() {
            "failure_backoff"
        } else if self.saved.paused {
            "saved_pause"
        } else if self.saved.legacy_pause.is_some() {
            "legacy_pause"
        } else {
            "wrapup_retry"
        };
        let retry = self
            .retry
            .as_ref()
            .and_then(|retry| retry.pause_details(now));
        tracing::info!(
            runner = %key.runner,
            harness = %key.harness,
            session = %key.session,
            projection_source = %source,
            cause = %cause,
            failure_at_ms = self.failure_at_ms,
            saved_pause = self.saved.paused,
            legacy_pause_ms = self.saved.legacy_pause,
            retry_tries = retry.map(|details| details.tries),
            retry_next_ms = ?retry.and_then(|details| details.next_ms),
            retry_stopped = retry.map(|details| details.stopped),
            retry_expires_ms = ?retry.and_then(|details| details.expires_ms),
            retry_timer_live = retry.map(|_| self.timer_live),
            "ck-mc: app read: summarizer answered paused"
        );
    }
}

struct Kept {
    projection: Projection,
    deadline: Option<i64>,
    active: bool,
}

/// A single deadline queue on the Replica thread, including waits and
/// retention that expire after their worker is freed. The cold cache keeps
/// only the checkpoint, not the transcript or the worker's live state.
#[derive(Default)]
pub(super) struct Tracker {
    entries: HashMap<SessionRef, Kept>,
    deadlines: BTreeMap<i64, HashSet<SessionRef>>,
    cold: ColdCache,
    pause_logs: PauseLogs,
}

#[derive(Default)]
struct PauseLogs {
    last: HashMap<SessionRef, Instant>,
    next_sweep: Option<Instant>,
}

impl PauseLogs {
    fn permit(&mut self, key: &SessionRef, now: Instant) -> bool {
        if self.next_sweep.is_none_or(|next| now >= next) {
            self.last
                .retain(|_, last| now.duration_since(*last) < PAUSE_LOG_INTERVAL);
            self.next_sweep = Some(now + PAUSE_LOG_INTERVAL);
        }
        if self
            .last
            .get(key)
            .is_some_and(|last| now.duration_since(*last) < PAUSE_LOG_INTERVAL)
        {
            return false;
        }
        self.last.insert(key.clone(), now);
        true
    }
}

#[derive(Default)]
struct ColdCache {
    entries: HashMap<SessionRef, (u64, Projection)>,
    order: BTreeMap<u64, SessionRef>,
    seq: u64,
}

impl ColdCache {
    fn remove(&mut self, key: &SessionRef) -> Option<Projection> {
        let (seq, projection) = self.entries.remove(key)?;
        self.order.remove(&seq);
        Some(projection)
    }

    fn insert(&mut self, key: SessionRef, projection: Projection) {
        self.remove(&key);
        self.seq += 1;
        self.order.insert(self.seq, key.clone());
        self.entries.insert(key, (self.seq, projection));
        if self.entries.len() > COLD_LIMIT {
            let (_, oldest) = self.order.pop_first().expect("over capacity");
            self.entries.remove(&oldest);
        }
    }
}

impl Tracker {
    pub(super) fn remove(&mut self, key: &SessionRef) {
        self.cold.remove(key);
        self.remove_tracked(key);
    }

    fn remove_tracked(&mut self, key: &SessionRef) {
        if let Some(deadline) = self.entries.remove(key).and_then(|kept| kept.deadline) {
            if let Some(keys) = self.deadlines.get_mut(&deadline) {
                keys.remove(key);
                if keys.is_empty() {
                    self.deadlines.remove(&deadline);
                }
            }
        }
    }

    pub(super) fn invalidate_saved(&mut self, key: &SessionRef) {
        self.cold.remove(key);
        if self.entries.get(key).is_some_and(|kept| !kept.active) {
            self.remove_tracked(key);
        }
    }

    fn install(&mut self, key: SessionRef, projection: Projection, active: bool, now: i64) {
        self.remove_tracked(&key);
        let deadline = projection.deadline(now);
        if let Some(deadline) = deadline {
            self.deadlines
                .entry(deadline)
                .or_default()
                .insert(key.clone());
        }
        if active || deadline.is_some() {
            self.entries.insert(
                key,
                Kept {
                    projection,
                    deadline,
                    active,
                },
            );
        }
    }

    pub(super) fn release(&mut self, key: &SessionRef, now: i64) -> bool {
        if let Some(kept) = self.entries.get(key) {
            let mut projection = kept.projection.clone();
            projection.running = false;
            projection.timer_live = false;
            projection.hide_counts = false;
            if projection
                .wait
                .is_some_and(|(party, _)| party == Party::Person)
            {
                projection.wait = projection.retry.as_ref().and_then(Retry::waiting);
            }
            let changed = projection.watch_row(now) != kept.projection.watch_row(now);
            self.install(key.clone(), projection, false, now);
            return changed;
        }
        false
    }

    pub(super) fn sleep(&self, now: i64) -> Duration {
        self.deadlines
            .first_key_value()
            .map_or(cache::SWEEP_EVERY, |(at, _)| {
                cache::SWEEP_EVERY.min(Duration::from_millis(at.saturating_sub(now).max(0) as u64))
            })
    }

    pub(super) fn expire(&mut self, now: i64, watches: &mut watch::Hub) {
        while let Some((&at, _)) = self
            .deadlines
            .first_key_value()
            .filter(|(at, _)| **at <= now)
        {
            let keys = self.deadlines.remove(&at).expect("first deadline");
            for key in keys {
                let kept = self
                    .entries
                    .remove(&key)
                    .expect("scheduled summarizer status");
                if kept.projection.watch_row(at.saturating_sub(1)) != kept.projection.watch_row(now)
                {
                    watches.changed(key.clone());
                }
                self.install(key, kept.projection, kept.active, now);
            }
        }
    }
}

fn load(conn: &Connection, key: &SessionRef) -> rusqlite::Result<Projection> {
    #[derive(serde::Deserialize)]
    struct Checkpoint {
        saved: Option<Saved>,
        retry: Option<Retry>,
        #[serde(default)]
        placement_hold: Option<i64>,
    }
    let text: Option<String> = conn
        .query_row(
            "SELECT json_object('saved', json_extract(state, '$.summarizer_status'),
                                'retry', json_extract(state, '$.wrapup_retry'),
                                'placement_hold', json_extract(state, '$.drain.placement_hold_until_ms')) FROM sessions
          WHERE runner=?1 AND harness=?2 AND session=?3",
            params![key.runner, key.harness, key.session],
            |row| row.get(0),
        )
        .optional()?;
    text.map_or(Ok(Projection::default()), |text| {
        let state: Checkpoint = serde_json::from_str(&text).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        Ok(Projection {
            saved: state.saved.unwrap_or_default(),
            wait: state
                .retry
                .as_ref()
                .and_then(Retry::waiting)
                .filter(|(party, _)| *party == Party::Person),
            retry: state.retry,
            placement_hold_until_ms: state.placement_hold,
            ..Default::default()
        })
    })
}

impl Replica {
    pub(super) fn status_summarizer(&self, key: &SessionRef, now: i64) -> Result<Value, Refusal> {
        if let Some(projection) = self
            .summarizers
            .entries
            .get(key)
            .map(|kept| &kept.projection)
            .or_else(|| self.summarizers.cold.entries.get(key).map(|(_, kept)| kept))
        {
            return Ok(projection.row(now));
        }
        // A status poll need not subscribe to the next summarizer deadline.
        Ok(self.cold_summarizer(key)?.row(now))
    }

    fn cold_summarizer(&self, key: &SessionRef) -> Result<Projection, Refusal> {
        let projection = self
            .store
            .as_ref()
            .map(|conn| load(conn, key))
            .transpose()
            .map_err(|_| {
                refuse(
                    "store_unavailable",
                    "The session read projection is not ready.",
                    causes::chats_unreadable(),
                )
            })?;
        let mut projection = projection.unwrap_or_default();
        if let Some(gate) = self
            .stores
            .context
            .as_deref()
            .and_then(|path| crate::summary::follow::payer_gate_for_path(path, key))
        {
            use crate::summary::payer::Gate;
            match gate {
                Gate::Setup | Gate::Resting => projection.wait = Some((Party::Capacity, i64::MAX)),
                Gate::Timed { until_ms } => projection.wait = Some((Party::Capacity, until_ms)),
                Gate::Lost { .. } => {}
            }
        }
        Ok(projection)
    }

    pub(super) fn seed_summarizer(&mut self, key: &SessionRef, active: bool) {
        if let Some(kept) = self.summarizers.entries.get_mut(key) {
            kept.active |= active;
            if active {
                self.summarizers.cold.remove(key);
            }
            return;
        }
        if !active && self.summarizers.cold.entries.contains_key(key) {
            return;
        }
        let cached = self.summarizers.cold.remove(key);
        if let Ok(projection) = cached.map_or_else(|| self.cold_summarizer(key), Ok) {
            self.summarizers
                .install(key.clone(), projection, active, status_now());
        }
    }

    pub(super) fn update_summarizer(&mut self, key: &SessionRef, projection: Projection) -> bool {
        let now = status_now();
        let cold = self.summarizers.cold.remove(key);
        let old = self
            .summarizers
            .entries
            .get_mut(key)
            .map(|kept| {
                kept.active = true;
                &kept.projection
            })
            .or(cold.as_ref());
        if cold.is_none() && old == Some(&projection) {
            return false;
        }
        let changed =
            projection.watch_row(now) != old.unwrap_or(&Projection::default()).watch_row(now);
        self.summarizers.install(key.clone(), projection, true, now);
        changed
    }

    pub(super) fn cold_summarizer_stopped(&mut self, key: SessionRef, mut projection: Projection) {
        let now = status_now();
        let cached = self.summarizers.cold.remove(&key);
        let prior = self.summarizers.entries.get(&key);
        // The saved stop disarms retries, not the wait the replica is showing.
        if let Some(kept) = prior.filter(|kept| !kept.active) {
            projection.spend_limit = kept.projection.spend_limit;
            projection.placement_hold_until_ms = kept.projection.placement_hold_until_ms;
            projection.wait = kept
                .projection
                .wait(now)
                .filter(|(party, _)| *party != Party::Person);
        }
        let before = prior.map(|kept| &kept.projection).or(cached.as_ref());
        let changed =
            projection.watch_row(now) != before.unwrap_or(&Projection::default()).watch_row(now);
        self.summarizers
            .install(key.clone(), projection, false, now);
        if changed {
            self.watches.changed(key);
        }
    }

    pub(super) fn read_summarizer(
        &mut self,
        key: &SessionRef,
        params: &Map<String, Value>,
        now: i64,
    ) -> Result<Value, Refusal> {
        let (source, projection) = if let Some(kept) = self.summarizers.entries.get(key) {
            if let Some(cached) = self.summarizers.cold.remove(key) {
                self.summarizers.cold.insert(key.clone(), cached);
            }
            ("tracked", &kept.projection)
        } else {
            let (source, projection) = match self.summarizers.cold.remove(key) {
                Some(cached) => ("cold_cache", cached),
                None => ("store", self.cold_summarizer(key)?),
            };
            if projection.deadline(now).is_some() {
                self.summarizers
                    .install(key.clone(), projection.clone(), false, now);
            }
            self.summarizers.cold.insert(key.clone(), projection);
            (source, &self.summarizers.cold.entries[key].1)
        };
        let row = projection.row(now);
        let mut result = conditional(params, &row)?;
        result["section"] = json!("summarizer");
        if result["state"] == "ready" {
            if row["summarizer"]["state"] == "paused"
                && tracing::enabled!(tracing::Level::INFO)
                && self.summarizers.pause_logs.permit(key, Instant::now())
            {
                projection.log_pause(key, source, now);
            }
            result["row"] = row;
        }
        envelope("session_data.read", &mut result);
        Ok(result)
    }
}

pub(super) fn status_now() -> i64 {
    crate::summary::account_wait::now_ms()
}

#[cfg(test)]
mod cause_tests;
#[cfg(test)]
mod spend_limit_tests;
#[cfg(test)]
mod tests;
