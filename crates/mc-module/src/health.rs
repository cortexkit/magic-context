//! The daemon's health report reads only state already held by this process.

use std::{borrow::Cow, fmt};

use serde_json::json;
use subc_client_rs::{HealthReport, HealthStatus};

use crate::config::SettingsSource;

pub(crate) mod summaries {
    pub(crate) const CONTEXT_DB: &str = include_str!("health-summary/context-db.txt");
    pub(crate) const SESSIONS_DB: &str = include_str!("health-summary/sessions-db.txt");
    pub(crate) const JOIN_HISTORY: &str = include_str!("health-summary/join-history.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const REPLICA_STORE: &str = include_str!("health-summary/replica-store.txt");
    pub(crate) const BUS: &str = include_str!("health-summary/bus.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const EPOCH_HOLD: &str = include_str!("health-summary/epoch-hold.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const HUB_HOLD: &str = include_str!("health-summary/hub-hold.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const REPLICA_FAILURE: &str = include_str!("health-summary/replica-failure.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const HUB_SPACE_FULL: &str = include_str!("health-summary/hub-space-full.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const HUB_SPACE_NEAR_LIMIT: &str =
        include_str!("health-summary/hub-space-near-limit.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const HUB_SPACE_WARNING: &str = include_str!("health-summary/hub-space-warning.txt");
    #[cfg(any(feature = "managed-settings", test))]
    pub(crate) const DEFAULT_SETTINGS: &str = include_str!("health-summary/default-settings.txt");
    #[cfg(any(feature = "memory-replica", test))]
    pub(crate) const SNAPSHOT: &str = include_str!("health-summary/snapshot.txt");
}

// Declaration order is priority for the person's one sentence. Operator detail
// keeps the order in which the checks record their reasons.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(Clone))]
enum Reason {
    ContextDb,
    SessionsDb,
    JoinHistory(i64),
    #[cfg(any(feature = "memory-replica", test))]
    ReplicaStore(String),
    BusUnreachable,
    #[cfg(any(feature = "memory-replica", test))]
    EpochHold(u64),
    #[cfg(feature = "memory-replica")]
    SharedEpochHold,
    #[cfg(any(feature = "memory-replica", test))]
    HubHold,
    #[cfg(any(feature = "memory-replica", test))]
    HubSpaceFull,
    #[cfg(feature = "memory-replica")]
    SharedUndisplayed(String),
    #[cfg(any(feature = "memory-replica", test))]
    ReplicaFailure {
        kind: &'static str,
        error: String,
        age_seconds: u64,
    },
    #[cfg(any(feature = "managed-settings", test))]
    DefaultSettings,
    #[cfg(any(feature = "memory-replica", test))]
    SnapshotStale,
    #[cfg(any(feature = "memory-replica", test))]
    SnapshotUnavailable(&'static str),
    #[cfg(any(feature = "memory-replica", test))]
    HubSpaceNearLimit(u128),
    #[cfg(any(feature = "memory-replica", test))]
    HubSpaceWarning(u128),
}

impl Reason {
    fn summary(&self) -> Cow<'static, str> {
        let text = match self {
            Self::ContextDb => summaries::CONTEXT_DB,
            Self::SessionsDb => summaries::SESSIONS_DB,
            Self::JoinHistory(_) => summaries::JOIN_HISTORY,
            #[cfg(any(feature = "memory-replica", test))]
            Self::ReplicaStore(_) => summaries::REPLICA_STORE,
            Self::BusUnreachable => summaries::BUS,
            #[cfg(any(feature = "memory-replica", test))]
            Self::EpochHold(_) => summaries::EPOCH_HOLD,
            #[cfg(feature = "memory-replica")]
            Self::SharedEpochHold => summaries::EPOCH_HOLD,
            #[cfg(any(feature = "memory-replica", test))]
            Self::HubHold => summaries::HUB_HOLD,
            #[cfg(any(feature = "memory-replica", test))]
            Self::HubSpaceFull => summaries::HUB_SPACE_FULL,
            #[cfg(feature = "memory-replica")]
            Self::SharedUndisplayed(text) => return Cow::Owned(text.clone()),
            #[cfg(any(feature = "memory-replica", test))]
            Self::ReplicaFailure { .. } => summaries::REPLICA_FAILURE,
            #[cfg(any(feature = "managed-settings", test))]
            Self::DefaultSettings => summaries::DEFAULT_SETTINGS,
            #[cfg(any(feature = "memory-replica", test))]
            Self::SnapshotStale | Self::SnapshotUnavailable(_) => summaries::SNAPSHOT,
            #[cfg(any(feature = "memory-replica", test))]
            Self::HubSpaceNearLimit(percent) | Self::HubSpaceWarning(percent) => {
                let template = if matches!(self, Self::HubSpaceNearLimit(_)) {
                    summaries::HUB_SPACE_NEAR_LIMIT
                } else {
                    summaries::HUB_SPACE_WARNING
                };
                return template
                    .trim_end()
                    .replace("{percent}", &percent.to_string())
                    .into();
            }
        };
        text.strip_suffix('\n').unwrap_or(text).into()
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContextDb => out.write_str("mc.db was not opened"),
            Self::SessionsDb => out.write_str("sessions.db was not opened"),
            Self::JoinHistory(seq) => write!(out, "fleet join history disagrees at sequence {seq}"),
            #[cfg(any(feature = "memory-replica", test))]
            Self::ReplicaStore(error) => write!(out, "mc.db replica read failed: {error}"),
            Self::BusUnreachable => out.write_str("bus_unreachable"),
            #[cfg(any(feature = "memory-replica", test))]
            Self::EpochHold(epoch) => {
                write!(
                    out,
                    "replica stream held for fleet epoch {epoch} for over an hour"
                )
            }
            #[cfg(feature = "memory-replica")]
            Self::SharedEpochHold => out.write_str("shared memories are waiting for an earlier fleet key"),
            #[cfg(any(feature = "memory-replica", test))]
            Self::HubHold => {
                out.write_str("replica memory sharing held for the hub state for over an hour")
            }
            #[cfg(any(feature = "memory-replica", test))]
            Self::HubSpaceFull => out.write_str("the hub refused a change at the memory stream's byte limit"),
            #[cfg(feature = "memory-replica")]
            Self::SharedUndisplayed(text) => out.write_str(text),
            #[cfg(any(feature = "memory-replica", test))]
            Self::HubSpaceNearLimit(percent) | Self::HubSpaceWarning(percent) => {
                write!(out, "the hub's memory stream is at {percent}% of its byte limit")
            }
            #[cfg(any(feature = "memory-replica", test))]
            Self::ReplicaFailure {
                kind,
                error,
                age_seconds,
            } => write!(
                out,
                "replica memory sharing has failed for over an hour ({kind}, {age_seconds} s): {error}"
            ),
            #[cfg(any(feature = "managed-settings", test))]
            Self::DefaultSettings => {
                out.write_str("running default settings until they are approved")
            }
            #[cfg(any(feature = "memory-replica", test))]
            Self::SnapshotStale => {
                out.write_str("replica health snapshot is stale (no refresh for 10 min)")
            }
            #[cfg(any(feature = "memory-replica", test))]
            Self::SnapshotUnavailable(detail) => out.write_str(detail),
        }
    }
}

pub(crate) struct Health {
    pub(crate) context_found_version: Option<i64>,
    pub(crate) sessions_found_version: Option<u32>,
    pub(crate) session_count: usize,
    /// Chats in memory whose runner reads have been refused for over ten
    /// minutes: how many, and the wall time in ms the oldest refusal began.
    pub(crate) refused_reads: Option<(usize, i64)>,
    pub(crate) dreamer_enabled: bool,
    pub(crate) bus_connected: bool,
    pub(crate) bus_unreachable: bool,
    pub(crate) sharing: crate::replica::sharing::State,
    pub(crate) settings_source: SettingsSource,
    pub(crate) join_history_conflict: Option<crate::replica::join_history::Divergence>,
    #[cfg(feature = "memory-replica")]
    pub(crate) replica: Option<std::sync::Arc<crate::replica::health::Health>>,
}

impl Health {
    pub(crate) fn report(self) -> HealthReport {
        #[cfg(feature = "memory-replica")]
        let shared = self
            .replica
            .as_ref()
            .and_then(|replica| replica.shared.get())
            .map(|health| health.snapshot());
        self.report_inner(
            #[cfg(feature = "memory-replica")]
            shared.as_ref(),
        )
    }

    /// Once the change-over takes ownership, it supplies the new task's
    /// snapshot in place of the old replica's counters and failure reasons.
    #[cfg(feature = "memory-replica")]
    #[allow(dead_code)]
    pub(crate) fn report_shared(
        self,
        sharing: &crate::sharing_live::report::Snapshot,
    ) -> HealthReport {
        self.report_inner(Some(sharing))
    }

    fn report_inner(
        self,
        #[cfg(feature = "memory-replica")] shared: Option<&crate::sharing_live::report::Snapshot>,
    ) -> HealthReport {
        let mut reasons = Vec::new();
        let context_open = self.context_found_version.is_some();
        let sessions_open = self.sessions_found_version.is_some();
        if !context_open {
            reasons.push(Reason::ContextDb);
        }
        if !sessions_open {
            reasons.push(Reason::SessionsDb);
        }
        if self.bus_unreachable {
            reasons.push(Reason::BusUnreachable);
        }
        if let Some(conflict) = self.join_history_conflict {
            reasons.push(Reason::JoinHistory(conflict.seq));
        }
        #[cfg(feature = "managed-settings")]
        if self.settings_source == SettingsSource::Defaults {
            reasons.push(Reason::DefaultSettings);
        }

        let context_supported = crate::context_db::SCHEMA_VERSION;
        let sessions_supported = crate::store::SCHEMA_VERSION;
        let mut metrics = json!({
            "headline": ["session_count", "bus_connected", "context_db_schema_version", "sessions_db_schema_version", "dreamer_enabled", "settings_source"],
            "session_count": self.session_count,
            "bus_connected": self.bus_connected,
            "context_db_schema_version": context_open.then_some(context_supported),
            "sessions_db_schema_version": sessions_open.then_some(sessions_supported),
            "dreamer_enabled": self.dreamer_enabled,
            "settings_source": self.settings_source.as_str(),
            "replica_hub_join_divergence": self.join_history_conflict,
            "store": {
                "opened": context_open && sessions_open,
                "context_db_schema_version": context_open.then_some(context_supported),
                "sessions_db_schema_version": sessions_open.then_some(sessions_supported),
            },
            "sessions": {"count": self.session_count},
            "dreamer": {"enabled": self.dreamer_enabled},
            "bus": {"connected": self.bus_connected},
        });
        if let Some(found) = self
            .context_found_version
            .filter(|v| *v != i64::from(context_supported))
        {
            metrics["context_db_found_version"] = json!(found);
        }
        if let Some(found) = self
            .sessions_found_version
            .filter(|v| *v != sessions_supported)
        {
            metrics["sessions_db_found_version"] = json!(found);
        }
        #[cfg(feature = "memory-replica")]
        if let Some(health) = &self.replica {
            health.rollout_metrics(&mut metrics);
        }
        #[cfg(feature = "memory-replica")]
        if let Some(shared) = shared {
            shared.write_metrics(&mut metrics);
            if shared.key_hold() {
                reasons.push(Reason::SharedEpochHold);
            }
            if shared.space_full() {
                reasons.push(Reason::HubSpaceFull);
            }
            if let Some(headline) = shared.undisplayed_headline() {
                reasons.push(Reason::SharedUndisplayed(headline));
            }
            let headline = metrics["headline"].as_array_mut().expect("headline array");
            headline.push(json!("replica_unsent_count"));
            headline.push(json!("replica_epoch_holds"));
        } else {
            let health = self.replica.as_deref();
            metrics["replica"] = replica(health, &mut reasons);
            metrics["replica_unsent_count"] = metrics["replica"]["unsent_count"].clone();
            metrics["replica_failing_seconds"] =
                json!(replica_failing_seconds(health, &mut reasons));
            replica_hub_space(health, self.sharing, &mut metrics, &mut reasons);
            metrics["replica_epoch_holds"] = metrics["replica"]["epoch_holds"]["count"].clone();
            let auth_rejects = metrics["replica"]["auth_reject_count"].clone();
            let show_auth_rejects = auth_rejects.as_u64().unwrap_or_default() > 0;
            metrics["replica_auth_rejects"] = auth_rejects;
            metrics["replica_hub_state_holds"] =
                metrics["replica"]["hub_state_holds"]["count"].clone();
            metrics["replica_hub_join_holds"] = json!(self
                .replica
                .as_deref()
                .map(crate::replica::health::Health::join_hold_count));
            let headline = metrics["headline"].as_array_mut().expect("headline array");
            headline.push(json!("replica_unsent_count"));
            headline.push(json!("replica_epoch_holds"));
            if show_auth_rejects {
                headline.push(json!("replica_auth_rejects"));
            }
            headline.push(json!("replica_hub_state_holds"));
            headline.push(json!("replica_hub_join_holds"));
        }
        let waiting = metrics["replica"]["unsent_count"]
            .as_u64()
            .unwrap_or_default();
        #[cfg(feature = "memory-replica")]
        let history_unreadable = self
            .replica
            .as_deref()
            .is_some_and(crate::replica::health::Health::join_history_unreadable);
        #[cfg(not(feature = "memory-replica"))]
        let history_unreadable = false;
        // The link can be up while the join gate holds every send because
        // Entorhinal answers no history read; "on" would hide that.
        if metrics["memory_sharing"].is_null() {
            metrics["memory_sharing"] = json!(if history_unreadable
                && self.sharing == crate::replica::sharing::State::On
            {
                crate::replica::sharing::join_history_unreadable_headline(waiting)
            } else {
                self.sharing.headline(waiting)
            });
        }
        metrics["headline"]
            .as_array_mut()
            .expect("headline array")
            .push(json!("memory_sharing"));
        #[cfg(feature = "managed-settings")]
        if let Some(own) = match self.settings_source {
            SettingsSource::BesidePlugin => Some("its standard"),
            SettingsSource::SavedBesidePlugin => Some("its last approved"),
            _ => None,
        } {
            metrics["settings_file"] = json!(format!(
                "Legacy Magic Context's settings file stays as it is. CortexKit's own part uses {own} settings."
            ));
            metrics["headline"]
                .as_array_mut()
                .expect("headline array")
                .push(json!("settings_file"));
        }
        // Only while some chat's reads are refused, so a healthy module's
        // report stays as it was.
        if let Some((count, oldest_ms)) = self.refused_reads {
            let chats = if count == 1 { "chat has" } else { "chats have" };
            metrics["runner_reads_refused"] = json!(format!(
                "{count} {chats} had its runner refuse transcript reads for over ten minutes, the oldest since {}",
                crate::upkeep::iso_8601(oldest_ms)
            ));
            metrics["headline"]
                .as_array_mut()
                .expect("headline array")
                .push(json!("runner_reads_refused"));
        }

        let (status, detail, summary) = outcome(&reasons);
        HealthReport {
            status,
            detail,
            metrics: Some(metrics),
            summary,
        }
    }
}

pub(crate) fn add_chat_route_counts(report: &mut HealthReport, (open, closed_idle): (usize, u64)) {
    if let Some(metrics) = report.metrics.as_mut() {
        // These are ledger counts, not a daemon census: fixed module routes
        // are excluded, and the SDK may refuse or evict an entry independently.
        metrics["chat_routes_open"] = json!(open);
        metrics["chat_routes_closed_idle"] = json!(closed_idle);
    }
}

/// The module works without the plugin's old database, so its state stays as
/// it is. The line tells the person why their old chats aren't offered.
pub(crate) fn name_unreadable_old_database(report: &mut HealthReport) {
    let Some(metrics) = report.metrics.as_mut() else {
        return;
    };
    metrics["old_database"] = json!(
        "The database of Legacy Magic Context (context.db) can't be read, so its chats and memories can't be brought over. The file stays as it is."
    );
    if let Some(headline) = metrics["headline"].as_array_mut() {
        headline.push(json!("old_database"));
    }
}

fn outcome(reasons: &[Reason]) -> (HealthStatus, Option<String>, Option<String>) {
    let Some(first) = reasons.iter().min() else {
        return (HealthStatus::Ok, None, None);
    };
    let detail = reasons.iter().map(Reason::to_string).collect::<Vec<_>>();
    (
        HealthStatus::Degraded,
        Some(detail.join("; ")),
        Some(first.summary().into_owned()),
    )
}

#[cfg(feature = "memory-replica")]
fn replica_failing_seconds(
    health: Option<&crate::replica::health::Health>,
    reasons: &mut Vec<Reason>,
) -> u64 {
    const FAILURE_LIMIT: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    let Some(failure) = health.and_then(crate::replica::health::Health::failure) else {
        return 0;
    };
    let age = failure.since.elapsed();
    if age > FAILURE_LIMIT {
        reasons.push(Reason::ReplicaFailure {
            kind: failure.kind,
            error: failure.error,
            age_seconds: age.as_secs(),
        });
    }
    age.as_secs()
}

#[cfg(feature = "memory-replica")]
fn replica_hub_space(
    health: Option<&crate::replica::health::Health>,
    sharing: crate::replica::sharing::State,
    metrics: &mut serde_json::Value,
    reasons: &mut Vec<Reason>,
) {
    use crate::replica::sharing::State;

    let health = health.filter(|_| sharing != State::Disabled);
    let sample = health.and_then(crate::replica::health::Health::space);
    metrics["replica_hub_used_bytes"] = json!(sample.map(|sample| sample.space.used_bytes));
    metrics["replica_hub_limit_bytes"] = json!(sample.and_then(|sample| sample.space.limit_bytes));
    metrics["replica_hub_space_sample_age_seconds"] =
        json!(sample.map(|sample| sample.at.elapsed().as_secs()));

    let Some(health) = health.filter(|health| {
        sharing == State::On && health.hub_hold_age().is_none() && health.join_hold_count() == 0
    }) else {
        return;
    };
    if health.space_full() {
        reasons.push(Reason::HubSpaceFull);
    } else if let Some(space) = sample.map(|sample| sample.space) {
        if let Some(limit) = space.limit_bytes {
            // Use integer division to round down without overflowing large byte counts.
            let percent = u128::from(space.used_bytes) * 100 / u128::from(limit.get());
            match percent {
                95.. => reasons.push(Reason::HubSpaceNearLimit(percent)),
                75.. => reasons.push(Reason::HubSpaceWarning(percent)),
                _ => {}
            }
        }
    }
}

#[cfg(feature = "memory-replica")]
fn replica(
    health: Option<&crate::replica::health::Health>,
    reasons: &mut Vec<Reason>,
) -> serde_json::Value {
    const STALE_AFTER_SECS: u64 = 10 * 60;
    const HOLD_LIMIT_MS: i64 = 60 * 60 * 1000;

    let mut age = None;
    let mut store = None;
    if let Some(health) = health {
        match health.read() {
            Ok(sample) => {
                let since = sample.as_ref().map_or(health.started, |sample| sample.at);
                if since.elapsed().as_secs() >= STALE_AFTER_SECS {
                    reasons.push(Reason::SnapshotStale);
                }
                if let Some(sample) = sample {
                    age = Some(sample.at.elapsed().as_secs());
                    match sample.store {
                        Ok(value) => store = Some(value),
                        Err(error) => reasons.push(Reason::ReplicaStore(error)),
                    }
                }
            }
            Err(reason) => reasons.push(Reason::SnapshotUnavailable(reason)),
        }
    }
    let hold = store.and_then(|store| store.hold);
    if let Some((epoch, since)) = hold {
        if crate::memory_writes::now_ms().saturating_sub(since) > HOLD_LIMIT_MS {
            reasons.push(Reason::EpochHold(epoch));
        }
    }
    let hub_hold = health.and_then(crate::replica::health::Health::hub_hold_age);
    if hub_hold.is_some_and(|age| age > std::time::Duration::from_millis(HOLD_LIMIT_MS as u64)) {
        reasons.push(Reason::HubHold);
    }
    json!({
        "enabled": health.is_some(),
        "sample_age_seconds": age,
        "unsent_count": store.map(|store| store.unsent_count),
        "local_only_count": store.map(|store| store.local_only_count),
        "reject_count": store.map(|store| store.reject_count),
        "auth_reject_count": store.map(|store| store.auth_reject_count),
        "routine_skip_count": store.map(|store| store.routine_skip_count),
        "epoch_holds": {
            "count": store.map(|_| usize::from(hold.is_some())),
            "oldest_held_at_ms": hold.map(|(_, since)| since),
            "epochs": store.map(|_| hold.map(|(epoch, _)| epoch).into_iter().collect::<Vec<_>>()),
        },
        "hub_state_holds": {
            "count": health.map(|_| usize::from(hub_hold.is_some())),
            "age_seconds": hub_hold.map(|age| age.as_secs()),
        },
    })
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;

/// Since when the runner has refused one chat's transcript reads: the
/// monotonic time for the ten-minute threshold, and the wall time in ms for
/// the report. Shared by a session and its copies; the chat leaves the count
/// when the last of them is dropped.
#[derive(Debug, Default)]
pub(crate) struct RefusedSince(std::sync::Mutex<Option<(tokio::time::Instant, i64)>>);

impl RefusedSince {
    /// A read answered (`answered`) or was refused.
    pub(crate) fn note(&self, answered: bool) {
        let mut since = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if answered {
            *since = None;
        } else if since.is_none() {
            *since = Some((
                tokio::time::Instant::now(),
                crate::summary::account_wait::now_ms(),
            ));
        }
    }
}

/// Every chat in memory whose runner reads may be refused.
#[derive(Debug, Default)]
pub(crate) struct RefusedReads(std::sync::Mutex<Vec<std::sync::Weak<RefusedSince>>>);

impl RefusedReads {
    /// A new chat's record, counted while it lives.
    pub(crate) fn register(&self) -> std::sync::Arc<RefusedSince> {
        let since = std::sync::Arc::new(RefusedSince::default());
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(std::sync::Arc::downgrade(&since));
        since
    }

    /// How many chats have had their reads refused for longer than
    /// `longer_than`, and the wall time the oldest refusal began; None when
    /// no chat has. Chats no longer in memory are let go.
    pub(crate) fn over(&self, longer_than: std::time::Duration) -> Option<(usize, i64)> {
        let mut chats = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        chats.retain(|chat| chat.strong_count() > 0);
        let now = tokio::time::Instant::now();
        let refused: Vec<i64> = chats
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .filter_map(|chat| {
                *chat
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .filter(|(since, _)| now.duration_since(*since) > longer_than)
            .map(|(_, wall)| wall)
            .collect();
        Some((refused.len(), *refused.iter().min()?))
    }
}
