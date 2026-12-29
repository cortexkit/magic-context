use std::collections::BTreeSet;
use std::sync::Arc;

type Keys = BTreeSet<(String, String)>;

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) enum Sources {
    #[default]
    Unrestricted,
    Excluding(Arc<Keys>),
    Unreadable,
}

pub(super) type ReadSources = Arc<dyn Fn() -> Sources + Send + Sync>;

const UNVERIFIED: &str = "The chats this task can read could not be verified.";

impl Sources {
    pub(super) fn from_chats(chats: Option<Keys>, has_local_project: bool) -> Self {
        match chats {
            None => Self::Unreadable,
            Some(keys) if keys.is_empty() && !has_local_project => Self::Unrestricted,
            Some(keys) => Self::Excluding(Arc::new(keys)),
        }
    }
}

tokio::task_local! {
    pub(super) static CHAT_SOURCES: Sources;
    pub(super) static READ_SOURCES: ReadSources;
}

/// A personal Setup records that the chat is personal before enqueuing a write,
/// and an idle chat keeps the mark saved. Read marks *after* reading evidence
/// so a personal chat that starts during the query cannot enter a managed
/// question. Retain exclusions for chats that were erased during the read.
pub(super) fn verified<T>(mut read: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let Ok(current) = READ_SOURCES.try_with(Arc::clone) else {
        return read();
    };
    let mut before = current();
    for _ in 0..3 {
        if before == Sources::Unreadable {
            break;
        }
        let value = CHAT_SOURCES.sync_scope(before.clone(), &mut read)?;
        let after = match (current(), &before) {
            (Sources::Unreadable, _) => break,
            (Sources::Unrestricted, _) => return Ok(value),
            (Sources::Excluding(after), Sources::Excluding(prior)) if after.is_subset(prior) => {
                return Ok(value);
            }
            (Sources::Excluding(after), Sources::Excluding(prior)) => {
                Sources::Excluding(Arc::new(prior.union(&after).cloned().collect()))
            }
            (after, _) => after,
        };
        before = after;
    }
    Err(UNVERIFIED.into())
}

pub(super) fn failure(error: &str) -> bool {
    error == UNVERIFIED
}

pub(super) fn restricted() -> bool {
    CHAT_SOURCES
        .try_with(|sources| matches!(sources, Sources::Excluding(_)))
        .unwrap_or(false)
}

/// A suffix of the existing WHERE clause. Empty means the original SQL and
/// bindings go to SQLite unchanged. Only the serialized list is data; the
/// two column names are supplied by the fixed queries that call this.
pub(super) fn excluding(harness: &str, session: &str) -> String {
    CHAT_SOURCES
        .try_with(|sources| {
            let Sources::Excluding(keys) = sources else {
                return String::new();
            };
            if keys.is_empty() {
                return String::new();
            }
            let keys = serde_json::to_string(keys.as_ref())
                .expect("personal chat keys serialize")
                .replace('\'', "''");
            format!(
                " AND NOT EXISTS (SELECT 1 FROM json_each('{keys}') AS personal\n\
                 WHERE json_extract(personal.value, '$[0]') = {harness}\n\
                   AND json_extract(personal.value, '$[1]') = {session})"
            )
        })
        .unwrap_or_default()
}

/// Observations name only a session id. Show one only if its id can be
/// attributed to exactly one harness and that exact chat isn't personal.
pub(super) fn observation() -> String {
    if !restricted() {
        return String::new();
    }
    let exclude = excluding("source.harness", "source.session_id");
    format!(
        " AND (SELECT count(*) FROM session_projects AS known\n\
                    WHERE known.session_id = memory_observations.session_id) = 1\n\
              AND EXISTS (SELECT 1 FROM session_projects AS source\n\
                    WHERE source.session_id = memory_observations.session_id{exclude})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_db::ContextDb;
    use crate::dreamer::tasks::{reflect_events, review_user_memories};
    use rusqlite::params;

    #[test]
    fn no_personal_chats_leave_the_managed_query_suffix_empty() {
        CHAT_SOURCES.sync_scope(Sources::from_chats(Some(Keys::new()), false), || {
            assert_eq!(excluding("event.harness", "event.session_id"), "");
            assert_eq!(observation(), "");
        });
    }

    #[test]
    fn managed_reflection_rereads_when_personal_setup_and_its_first_event_race() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let admitted = Arc::new(AtomicBool::new(false));
        let read_sources: ReadSources = Arc::new({
            let admitted = admitted.clone();
            move || {
                if admitted.load(Ordering::SeqCst) {
                    Sources::from_chats(Some([("pi".into(), "new".into())].into()), false)
                } else {
                    Sources::Unrestricted
                }
            }
        });
        let kind = reflect_events::EventKind {
            tag: "causal_incident".into(),
            label: "incident".into(),
            key: "affected_surface".into(),
            fields: vec!["summary".into()],
        };
        let insert = |harness: &str, chat: &str, line: &str| {
            db.with_connection(|conn| {
            conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,'shared',1)", params![chat,harness]).unwrap();
            conn.execute("INSERT INTO compartment_events(session_id,compartment_id,kind,at_compartment,fields_json,created_at,harness) VALUES (?1,NULL,'causal_incident',1,?2,1,?3)", params![chat,serde_json::json!({"summary":line,"affected_surface":"shared"}).to_string(),harness]).unwrap();
        })
        };
        insert("opencode", "old", "The bronze telescope points north.");
        let mut reads = 0;
        let events = READ_SOURCES
            .sync_scope(read_sources, || {
                verified(|| {
                    reads += 1;
                    if reads == 1 {
                        admitted.store(true, Ordering::SeqCst);
                        insert("pi", "new", "The blue umbrella is a secret.");
                    }
                    db.with_connection(|conn| {
                        reflect_events::read_events(conn, "shared", std::slice::from_ref(&kind), 0)
                    })
                    .map_err(|error| error.to_string())
                })
            })
            .unwrap();
        assert_eq!(reads, 2);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].fields["summary"],
            "The bronze telescope points north."
        );
    }

    #[test]
    fn managed_reflection_and_observation_questions_omit_personal_sentences() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let keys = [("pi".into(), "personal'chat".into())]
            .into_iter()
            .collect();
        db.with_connection(|conn| {
            for (id, harness, chat, line) in [
                (1, "opencode", "managed-chat", "The bronze telescope points north."),
                (2, "pi", "personal'chat", "The blue umbrella is a secret."),
            ] {
                conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,'shared',1)", params![chat,harness]).unwrap();
                conn.execute("INSERT INTO compartment_events(id,session_id,compartment_id,kind,at_compartment,fields_json,created_at,harness) VALUES (?1,?2,NULL,'causal_incident',1,?3,1,?4)", params![id,chat,serde_json::json!({"summary":line,"affected_surface":"shared"}).to_string(),harness]).unwrap();
                conn.execute("INSERT INTO memory_observations(id,content,session_id,created_at) VALUES (?1,?2,?3,1)", params![id,line,chat]).unwrap();
            }
            conn.execute("INSERT INTO memory_observations(content,session_id,created_at) VALUES ('Unknown chat evidence.','missing',1)", []).unwrap();
            let kind = reflect_events::EventKind {
                tag: "causal_incident".into(), label: "incident".into(), key: "affected_surface".into(), fields: vec!["summary".into()],
            };
            assert_eq!(reflect_events::read_events(conn, "shared", std::slice::from_ref(&kind), 0).unwrap().len(), 2);
            assert_eq!(review_user_memories::pending_candidates(conn, 1).unwrap().len(), 3);
            CHAT_SOURCES.sync_scope(Sources::from_chats(Some(keys), true), || {
                let events = reflect_events::read_events(conn, "shared", &[kind], 0).unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].fields["summary"], "The bronze telescope points north.");
                let observations = review_user_memories::pending_candidates(conn, 1).unwrap();
                let question = review_user_memories::input(&[], &observations);
                assert!(question.contains("The bronze telescope points north."));
                assert!(!question.contains("The blue umbrella is a secret."));
                assert!(!question.contains("Unknown chat evidence."));
            });
        });
    }

    #[test]
    fn a_local_project_mark_preserves_unknown_observations_after_chat_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        db.with_connection(|conn| {
            conn.execute("INSERT INTO memory_observations(content,session_id,created_at) VALUES ('Evidence from a deleted chat.','deleted',1)", []).unwrap();
            CHAT_SOURCES.sync_scope(Sources::from_chats(Some(Keys::new()), true), || {
                assert!(review_user_memories::pending_candidates(conn, 1).unwrap().is_empty());
                assert_eq!(review_user_memories::decay(conn, i64::MAX).unwrap(), 0);
                assert_eq!(excluding("event.harness", "event.session_id"), "");
            });
            assert_eq!(review_user_memories::pending_candidates(conn, 1).unwrap().len(), 1);
        });
    }
}
