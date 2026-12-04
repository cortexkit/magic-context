use super::*;
use crate::session::wrapup_retry::Retry;
use crate::summary::account_wait::Party;
use rusqlite::OptionalExtension;
use std::time::Duration;

const RETENTION_MS: i64 = 10 * 60 * 1000;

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
            }
        }
        row
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Projection {
    pub(crate) saved: Saved,
    pub(crate) running: bool,
    pub(crate) wait: Option<(Party, i64)>,
    pub(crate) retry: Option<Retry>,
}

impl Projection {
    fn wrapup(&self, now: i64) -> Option<&Wrapup> {
        self.saved
            .wrapup
            .as_ref()
            .filter(|wrapup| wrapup.expires_ms().is_none_or(|expires| now < expires))
    }

    fn wait(&self, now: i64) -> Option<(Party, i64)> {
        self.wait.filter(|(_, until)| {
            !self.running && !self.retry.as_ref().is_some_and(Retry::stopped) && now < *until
        })
    }

    fn deadline(&self, now: i64) -> Option<i64> {
        self.wait(now)
            .map(|(_, until)| until)
            .into_iter()
            .chain(self.wrapup(now).and_then(Wrapup::expires_ms))
            .min()
    }

    fn watch_row(&self, now: i64) -> Value {
        let mut row = if self.running {
            json!({"state":"running"})
        } else if let Some((party, until)) = self.wait(now) {
            match party {
                Party::Account => json!({"state":"waiting","on":"account","until_ms":until}),
                Party::Person => json!({"state":"waiting","on":"person"}),
                Party::Capacity => json!({"state":"waiting","on":"capacity","until_ms":until}),
            }
        } else if self.saved.paused
            || self.saved.legacy_pause.is_some()
            || self.retry.as_ref().is_some_and(Retry::paused)
        {
            let mut row = json!({"state":"paused"});
            if let Some(next) = self.retry.as_ref().and_then(Retry::next) {
                row["until_ms"] = json!(next.at_ms);
            }
            row
        } else {
            json!({"state":"idle"})
        };
        if let Some(messages) = self.saved.unsummarized_messages {
            row["unsummarized_messages"] = json!(messages);
        }
        if let Some(wrapup) = self.wrapup(now) {
            row["wrapup"] = wrapup.row();
        }
        row
    }

    pub(crate) fn row(&self, now: i64) -> Value {
        let mut row = self.watch_row(now);
        if let Some(tokens) = self.saved.unsummarized_tokens {
            row["unsummarized_tokens"] = json!(tokens);
        }
        json!({"summarizer":row})
    }
}

struct Kept {
    projection: Projection,
    deadline: Option<i64>,
    active: bool,
}

/// A single deadline queue on the Replica thread, including waits/retention
/// that expire after their worker is freed. Chats with neither a live worker
/// nor a deadline are answered from SQLite.
#[derive(Default)]
pub(super) struct Tracker {
    entries: HashMap<SessionRef, Kept>,
    deadlines: BTreeMap<i64, HashSet<SessionRef>>,
}

impl Tracker {
    pub(super) fn remove(&mut self, key: &SessionRef) {
        if let Some(deadline) = self.entries.remove(key).and_then(|kept| kept.deadline) {
            if let Some(keys) = self.deadlines.get_mut(&deadline) {
                keys.remove(key);
                if keys.is_empty() {
                    self.deadlines.remove(&deadline);
                }
            }
        }
    }

    fn install(&mut self, key: SessionRef, projection: Projection, active: bool, now: i64) {
        self.remove(&key);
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

    pub(super) fn release(&mut self, key: &SessionRef) {
        if let Some(kept) = self.entries.get_mut(key) {
            if kept.deadline.is_some() {
                kept.active = false;
            } else {
                self.entries.remove(key);
            }
        }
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
    }
    let text: Option<String> = conn
        .query_row(
            "SELECT json_object('saved', json_extract(state, '$.summarizer_status'),
                                'retry', json_extract(state, '$.wrapup_retry')) FROM sessions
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
            wait: state.retry.as_ref().and_then(Retry::waiting),
            retry: state.retry,
            running: false,
        })
    })
}

impl Replica {
    fn cold_summarizer(&self, key: &SessionRef) -> Result<Projection, Refusal> {
        let projection = self
            .store
            .as_ref()
            .map(|conn| load(conn, key))
            .transpose()
            .map_err(|_| {
                error(
                    "store_unavailable",
                    "The session read projection is not ready.",
                )
            })?;
        Ok(projection.unwrap_or_default())
    }

    pub(super) fn seed_summarizer(&mut self, key: &SessionRef, active: bool) {
        if let Some(kept) = self.summarizers.entries.get_mut(key) {
            kept.active |= active;
        } else if let Ok(projection) = self.cold_summarizer(key) {
            self.summarizers
                .install(key.clone(), projection, active, status_now());
        }
    }

    pub(super) fn update_summarizer(&mut self, key: &SessionRef, projection: Projection) -> bool {
        let now = status_now();
        let old = self.summarizers.entries.get_mut(key).map(|kept| {
            kept.active = true;
            &kept.projection
        });
        if old == Some(&projection) {
            return false;
        }
        let changed =
            projection.watch_row(now) != old.unwrap_or(&Projection::default()).watch_row(now);
        self.summarizers.install(key.clone(), projection, true, now);
        changed
    }

    pub(super) fn read_summarizer(
        &mut self,
        key: &SessionRef,
        params: &Map<String, Value>,
        now: i64,
    ) -> Result<Value, Refusal> {
        let row = if let Some(kept) = self.summarizers.entries.get(key) {
            kept.projection.row(now)
        } else {
            let projection = self.cold_summarizer(key)?;
            let row = projection.row(now);
            self.summarizers
                .install(key.clone(), projection, false, now);
            row
        };
        let mut result = conditional(params, &row)?;
        result["section"] = json!("summarizer");
        if result["state"] == "ready" {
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
mod tests;
