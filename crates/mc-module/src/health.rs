//! The daemon's health report reads only state already held by this process.

use serde_json::json;
use subc_client_rs::{HealthReport, HealthStatus};

use crate::config::SettingsSource;

pub(crate) struct Health {
    pub(crate) context_open: bool,
    pub(crate) sessions_open: bool,
    pub(crate) session_count: usize,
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
        let mut reasons = Vec::<String>::new();
        if !self.context_open {
            reasons.push("context.db was not opened".into());
        }
        if !self.sessions_open {
            reasons.push("sessions.db was not opened".into());
        }
        if self.bus_unreachable {
            reasons.push("bus_unreachable".into());
        }
        if let Some(conflict) = self.join_history_conflict {
            reasons.push(format!(
                "fleet join history disagrees at sequence {}",
                conflict.seq
            ));
        }
        #[cfg(feature = "managed-settings")]
        if self.settings_source == SettingsSource::Defaults {
            reasons.push("running default settings until they are approved".into());
        }

        // Store constructors check or set the exact schema versions before
        // returning a handle. The schema cannot change while ck-mc serves it.
        let mut metrics = json!({
            "headline": ["session_count", "bus_connected", "context_db_schema_version", "sessions_db_schema_version", "dreamer_enabled", "settings_source"],
            "session_count": self.session_count,
            "bus_connected": self.bus_connected,
            "context_db_schema_version": self.context_open.then_some(crate::context_db::SCHEMA_VERSION),
            "sessions_db_schema_version": self.sessions_open.then_some(crate::store::SCHEMA_VERSION),
            "dreamer_enabled": self.dreamer_enabled,
            "settings_source": self.settings_source.as_str(),
            "replica_hub_join_divergence": self.join_history_conflict,
            "store": {
                "opened": self.context_open && self.sessions_open,
                "context_db_schema_version": self.context_open.then_some(crate::context_db::SCHEMA_VERSION),
                "sessions_db_schema_version": self.sessions_open.then_some(crate::store::SCHEMA_VERSION),
            },
            "sessions": {"count": self.session_count},
            "dreamer": {"enabled": self.dreamer_enabled},
            "bus": {"connected": self.bus_connected},
        });
        #[cfg(feature = "memory-replica")]
        {
            metrics["replica"] = replica(self.replica.as_deref(), &mut reasons);
            metrics["replica_unsent_count"] = metrics["replica"]["unsent_count"].clone();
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
        metrics["memory_sharing"] = json!(if history_unreadable
            && self.sharing == crate::replica::sharing::State::On
        {
            crate::replica::sharing::join_history_unreadable_headline(waiting)
        } else {
            self.sharing.headline(waiting)
        });
        metrics["headline"]
            .as_array_mut()
            .expect("headline array")
            .push(json!("memory_sharing"));

        let (status, detail) = if reasons.is_empty() {
            (HealthStatus::Ok, None)
        } else {
            (HealthStatus::Degraded, Some(reasons.join("; ")))
        };
        HealthReport {
            status,
            detail,
            metrics: Some(metrics),
            summary: None,
        }
    }
}

#[cfg(feature = "memory-replica")]
fn replica(
    health: Option<&crate::replica::health::Health>,
    reasons: &mut Vec<String>,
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
                    reasons.push("replica health snapshot is stale (no refresh for 10 min)".into());
                }
                if let Some(sample) = sample {
                    age = Some(sample.at.elapsed().as_secs());
                    match sample.store {
                        Ok(value) => store = Some(value),
                        Err(error) => {
                            reasons.push(format!("context.db replica read failed: {error}"))
                        }
                    }
                }
            }
            Err(reason) => reasons.push(reason.into()),
        }
    }
    let hold = store.and_then(|store| store.hold);
    if let Some((epoch, since)) = hold {
        if crate::memory_writes::now_ms().saturating_sub(since) > HOLD_LIMIT_MS {
            reasons.push(format!(
                "replica stream held for fleet epoch {epoch} for over an hour"
            ));
        }
    }
    let hub_hold = health.and_then(crate::replica::health::Health::hub_hold_age);
    if hub_hold.is_some_and(|age| age > std::time::Duration::from_millis(HOLD_LIMIT_MS as u64)) {
        reasons.push("replica memory sharing held for the hub state for over an hour".into());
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
