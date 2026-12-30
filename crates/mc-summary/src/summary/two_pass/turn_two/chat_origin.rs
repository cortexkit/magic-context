use mc_db::chat_sources::{self, ReadSources, Sources};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Access {
    read: ReadSources,
    harness: Option<String>,
    held: AtomicUsize,
}

tokio::task_local! {
    static ACCESS: Access;
    static SNAPSHOT: Sources;
    pub(super) static SCORING_ITEMS: Option<BTreeSet<i64>>;
}

pub async fn with_chat_sources<T>(
    read: ReadSources,
    harness: Option<String>,
    work: impl std::future::Future<Output = T>,
) -> T {
    ACCESS
        .scope(
            Access {
                read,
                harness,
                held: AtomicUsize::new(0),
            },
            async {
                let value = work.await;
                let held = ACCESS.with(|access| access.held.load(Ordering::Relaxed));
                if held > 0 {
                    tracing::info!(target: "mc_module::summary::two_pass::turn_two", held,
                "ck-mc: turn two: held work without matching chat provenance");
                }
                value
            },
        )
        .await
}

pub(super) fn note_held(count: usize) {
    let _ = ACCESS.try_with(|access| access.held.fetch_add(count, Ordering::Relaxed));
}

pub(super) fn active() -> bool {
    ACCESS.try_with(|_| ()).is_ok()
}

pub(super) fn personal() -> bool {
    ACCESS
        .try_with(|access| access.harness.is_some())
        .unwrap_or(false)
}

pub(super) fn verified<T>(mut read: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let Ok((current, personal)) =
        ACCESS.try_with(|access| (access.read.clone(), access.harness.is_some()))
    else {
        return read();
    };
    let current: ReadSources = if personal {
        std::sync::Arc::new(move || match current() {
            // The chat may have been deleted after this job took its route.
            Sources::Unrestricted => Sources::from_chats(Some(Default::default()), true),
            sources => sources,
        })
    } else {
        current
    };
    chat_sources::verified(&current, |sources| {
        SNAPSHOT.sync_scope(sources.clone(), &mut read)
    })
}

pub(super) fn count_without_filter<T>(read: impl FnOnce() -> T) -> Option<T> {
    restricting().then(|| SNAPSHOT.sync_scope(Sources::Unrestricted, read))
}

pub(super) fn restricting() -> bool {
    SNAPSHOT.try_with(Sources::restricted).unwrap_or(false)
}

pub(super) fn for_chat(harness: &str, session: &str) -> String {
    let app = ACCESS
        .try_with(|access| access.harness.clone())
        .ok()
        .flatten();
    SNAPSHOT
        .try_with(|sources| match app {
            None => sources.excludes(harness, session),
            Some(app) => {
                let Some(personal) = sources.personal() else {
                    return " AND 0".into();
                };
                let own = personal
                    .iter()
                    .filter(|(harness, _)| *harness == app)
                    .cloned()
                    .collect();
                format!(
                    " AND {}",
                    chat_sources::matches_keys(&chat_sources::sql_keys(&own), harness, session)
                )
            }
        })
        .unwrap_or_default()
}

/// A pending classification item names only a session id. All sources of
/// known harnesses must agree before it can borrow that chat's provenance.
pub(super) fn for_scoring_item() -> String {
    if !restricting() {
        return String::new();
    }
    let saved = SNAPSHOT
        .try_with(|sources| {
            let mut keys = sources.known().cloned().unwrap_or_default();
            if let Some(personal) = sources.personal() {
                keys.extend(personal.iter().cloned());
            }
            chat_sources::sql_keys(&keys)
        })
        .unwrap_or_else(|_| "[]".into());
    let kind = for_chat("origin.harness", "i.source_session_id");
    let interrupted = if personal() {
        format!(" AND NOT EXISTS (SELECT 1 FROM memory_stage_attempts AS a,
          json_each(CASE WHEN json_valid(a.request_json) THEN a.request_json END, '$.items') AS item
          WHERE a.project_path = i.project_path AND a.state = '{}' AND item.value = i.enqueue_sequence)", super::APP_INTERRUPTED)
    } else {
        String::new()
    };
    format!(" AND EXISTS (SELECT 1 FROM (
        SELECT min(harness) AS harness FROM (
            SELECT s.harness FROM session_projects AS s WHERE s.session_id = i.source_session_id
            UNION SELECT a.harness FROM memory_stage_attempts AS a WHERE a.session_id = i.source_session_id
            UNION SELECT json_extract(value, '$[0]') FROM json_each('{saved}')
              WHERE json_extract(value, '$[1]') = i.source_session_id
        ) HAVING count(*) = 1
    ) AS origin WHERE origin.harness <> '' {kind}){interrupted}")
}

pub(super) fn route_matches(harness: &str, session: &str) -> bool {
    let Ok((app, read)) = ACCESS.try_with(|access| (access.harness.clone(), access.read.clone()))
    else {
        return true;
    };
    if harness.is_empty() || session.is_empty() {
        return false;
    }
    match (app, read()) {
        (_, Sources::Unreadable) => false,
        (None, Sources::Unrestricted) => true,
        (Some(_), Sources::Unrestricted) => false,
        (app, Sources::Mixed { personal, .. }) => {
            let found = personal.contains(&(harness.into(), session.into()));
            if let Some(app) = app {
                found && harness == app
            } else {
                !found
            }
        }
    }
}

pub(super) fn recovered_evidence_matches(
    db: &super::ContextDb,
    request: &serde_json::Value,
) -> Result<bool, String> {
    verified(|| {
        if !restricting() {
            return Ok(true);
        }
        let facts: Vec<_> = super::sent_attempts(request).into_keys().collect();
        let items = super::sent_items(request);
        db.with_connection(|conn| {
            let fact_count: i64 = conn.query_row(
                &format!(
                    "SELECT count(*) FROM memory_pending_facts f
                 JOIN memory_publications p ON p.publication_id=f.publication_id
                 {} WHERE f.id IN (SELECT value FROM json_each(?1)){}",
                    super::PUBLISHED_SOURCE,
                    super::fact_origin(),
                ),
                [serde_json::json!(facts).to_string()],
                |row| row.get(0),
            )?;
            let item_count: i64 = conn.query_row(
                &format!(
                    "SELECT count(*) FROM memory_classification_items i
                 WHERE i.enqueue_sequence IN (SELECT value FROM json_each(?1)){}",
                    for_scoring_item(),
                ),
                [serde_json::json!(items).to_string()],
                |row| row.get(0),
            )?;
            Ok::<_, rusqlite::Error>(
                fact_count == facts.len() as i64 && item_count == items.len() as i64,
            )
        })
        .map_err(|error| error.to_string())
    })
}

#[cfg(test)]
mod tests;
