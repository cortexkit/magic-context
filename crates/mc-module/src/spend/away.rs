//! A limit that the person set also holds while the Spending Tracker gives no
//! readable answer (budget contract, "When the owner is absent or slow").
//!
//! With each permission the tracker says whether any limit could apply to
//! that kind of paid call at all. That last word, and whether such a tracker
//! is installed, decide while it is away. Both are kept over a restart: an
//! update restarts this module and the tracker in the same minute.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

use super::{RETRY_FIRST, RETRY_MAX};

/// Named on the route to the tracker, so that it adds the word to a permission.
pub(crate) const LIMITS_KNOWN: &str = "limits-known/v1";
/// Provided by a tracker that knows the word.
pub(crate) const PROVIDES_LIMITS_KNOWN: &str = "budget-limits-known/v1";
const KEY: &str = "ck_mc_spending_limits";

/// Whether a tracker that knows the word is installed on this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tracker {
    /// It doesn't have to run at the moment.
    Installed,
    /// Nobody keeps limits here, the person switched the tracker off, or it
    /// is older and doesn't say the word.
    Missing,
}

/// What a paid call does while the tracker gives no readable answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rule {
    /// The person has no limit that could apply.
    NoLimit,
    /// Nobody here can say whether there is one.
    Unguarded,
    /// There may be a limit, and nobody can check it now.
    Hold,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Known {
    /// The kinds of paid calls to which no limit applies.
    without_limit: BTreeSet<String>,
    tracker: Option<Tracker>,
}

#[derive(Debug, Default)]
struct State {
    known: Known,
    /// The kinds whose word came in this run of the program.
    heard: BTreeSet<&'static str>,
    questions: u64,
    /// How many questions had been asked when a limit last showed, by kind.
    limit_seen: HashMap<&'static str, u64>,
}

#[derive(Debug, Default)]
pub(super) struct Away {
    state: Mutex<State>,
    changed: Notify,
}

impl Away {
    /// The number of a question that goes out now.
    pub(super) fn asks(&self) -> u64 {
        let mut state = self.state.lock().expect("spending limits");
        state.questions += 1;
        state.questions
    }

    /// The word of the readable answer to the question with this number.
    pub(super) fn heard(&self, kind: &'static str, question: u64, no_limit: bool) {
        let mut state = self.state.lock().expect("spending limits");
        let before = state.known.clone();
        if !no_limit {
            let asked = state.questions;
            state.limit_seen.insert(kind, asked);
            state.known.without_limit.remove(kind);
        } else if state
            .limit_seen
            .get(kind)
            // An answer that was on its way when a limit showed is older than it.
            .is_none_or(|limit_seen| question > *limit_seen)
        {
            state.known.without_limit.insert(kind.to_owned());
        } else {
            return;
        }
        state.heard.insert(kind);
        if state.known != before {
            self.changed.notify_one();
        }
    }

    /// `tracker` is what the service says now; `None` when it can't say it,
    /// and then its last answer counts.
    pub(super) fn rule(&self, kind: &str, tracker: Option<Tracker>) -> Rule {
        let mut state = self.state.lock().expect("spending limits");
        if tracker.is_some() && state.known.tracker != tracker {
            state.known.tracker = tracker;
            self.changed.notify_one();
        }
        match state.known.tracker {
            Some(Tracker::Missing) => Rule::Unguarded,
            Some(Tracker::Installed) if state.known.without_limit.contains(kind) => Rule::NoLimit,
            Some(Tracker::Installed) | None => Rule::Hold,
        }
    }

    /// Take over what the program knew before its restart, except for what
    /// this run of it has heard already.
    fn remember(&self, saved: Known) {
        let mut state = self.state.lock().expect("spending limits");
        let heard = state.heard.clone();
        let before = saved.clone();
        state.known.without_limit.extend(
            saved
                .without_limit
                .into_iter()
                .filter(|kind| !heard.contains(kind.as_str())),
        );
        state.known.tracker = state.known.tracker.or(saved.tracker);
        if state.known != before {
            self.changed.notify_one();
        }
    }

    pub(super) async fn keep(&self, db: PathBuf) {
        if let Some(saved) = retried(&db, read).await {
            self.remember(saved);
        }
        loop {
            self.changed.notified().await;
            let known = self.state.lock().expect("spending limits").known.clone();
            retried(&db, move |db| write(db, &known)).await;
        }
    }
}

/// Whether an answer says that no limit could apply. Every other word means
/// that there may be one, and so does a missing one.
pub(super) fn says_no_limit(reply: &[u8]) -> bool {
    serde_json::from_slice::<Value>(reply)
        .is_ok_and(|reply| reply["result"]["limits"].as_str() == Some("none"))
}

/// The store can be locked for a while; nothing waits for this.
async fn retried<T: Send + 'static>(
    db: &Path,
    work: impl Fn(&Path) -> rusqlite::Result<T> + Clone + Send + 'static,
) -> T {
    let mut backoff = RETRY_FIRST;
    loop {
        let (db, work) = (db.to_owned(), work.clone());
        let error = match tokio::task::spawn_blocking(move || work(&db)).await {
            Ok(Ok(done)) => return done,
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        if backoff == RETRY_FIRST {
            tracing::warn!(%error, "ck-mc: what is known about spending limits could not be read or saved; trying again");
        }
        tokio::time::sleep(backoff).await;
        backoff = (2 * backoff).min(RETRY_MAX);
    }
}

fn open(db: &Path) -> rusqlite::Result<Connection> {
    let db = crate::sqlite_checkpoint::open_context(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

fn read(db: &Path) -> rusqlite::Result<Option<Known>> {
    let value: Option<String> = open(db)?
        .query_row(
            "SELECT value FROM context_store_meta WHERE key = ?1",
            [KEY],
            |row| row.get(0),
        )
        .optional()?;
    // Unreadable counts like nothing known: then paid calls wait.
    Ok(value.and_then(|value| serde_json::from_str(&value).ok()))
}

fn write(db: &Path, known: &Known) -> rusqlite::Result<()> {
    let value = serde_json::to_string(known).expect("plain data");
    open(db)?.execute(
        "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (KEY, value),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIND: &str = "embedding";

    #[test]
    fn the_last_word_decides_only_where_a_tracker_that_says_it_is_installed() {
        let away = Away::default();
        let installed = Some(Tracker::Installed);
        // Nothing known yet, neither about limits nor about the tracker.
        assert_eq!(away.rule(KIND, None), Rule::Hold);
        assert_eq!(away.rule(KIND, installed), Rule::Hold);
        let question = away.asks();
        away.heard(KIND, question, true);
        assert_eq!(away.rule(KIND, installed), Rule::NoLimit);
        assert_eq!(away.rule("rerank", installed), Rule::Hold);
        assert_eq!(away.rule(KIND, Some(Tracker::Missing)), Rule::Unguarded);
        // The service doesn't answer: what it said last counts.
        assert_eq!(away.rule(KIND, None), Rule::Unguarded);
        assert_eq!(away.rule(KIND, installed), Rule::NoLimit);
        assert_eq!(away.rule(KIND, None), Rule::NoLimit);
    }

    #[test]
    fn an_answer_that_was_on_its_way_does_not_hide_a_new_limit() {
        let away = Away::default();
        let rule = || away.rule(KIND, Some(Tracker::Installed));
        let (first, second) = (away.asks(), away.asks());
        away.heard(KIND, second, false);
        away.heard(KIND, first, true);
        assert_eq!(rule(), Rule::Hold);
        // Its own number is no newer than the limit it showed.
        away.heard(KIND, second, true);
        assert_eq!(rule(), Rule::Hold);
        let third = away.asks();
        away.heard(KIND, third, true);
        assert_eq!(rule(), Rule::NoLimit);
    }

    #[test]
    fn only_the_word_none_says_that_no_limit_applies() {
        for (reply, none) in [
            (r#"{"result":{"decision":"allow","limits":"none"}}"#, true),
            (r#"{"result":{"decision":"allow","limits":"set"}}"#, false),
            (r#"{"result":{"decision":"allow","limits":"later"}}"#, false),
            (r#"{"result":{"decision":"allow"}}"#, false),
        ] {
            assert_eq!(says_no_limit(reply.as_bytes()), none, "{reply}");
        }
    }

    #[tokio::test]
    async fn a_restart_keeps_what_was_known_but_not_over_a_newer_word() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("mc.db");
        drop(crate::context_db::ContextDb::create_for_tests(&db).unwrap());
        let rule = |away: &Away, kind| away.rule(kind, None);
        let kept = |away: std::sync::Arc<Away>| {
            let db = db.clone();
            tokio::spawn(async move { away.keep(db).await })
        };
        let until = async |ready: &dyn Fn() -> bool| {
            tokio::time::timeout(Duration::from_secs(20), async {
                while !ready() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the store follows");
        };

        let before = std::sync::Arc::new(Away::default());
        for kind in [KIND, "rerank"] {
            let question = before.asks();
            before.heard(kind, question, true);
        }
        assert_eq!(before.rule(KIND, Some(Tracker::Installed)), Rule::NoLimit);
        let task = kept(before.clone());
        until(&|| {
            read(&db)
                .unwrap()
                .is_some_and(|known| known.tracker.is_some() && known.without_limit.len() == 2)
        })
        .await;
        task.abort();

        // The first answer after the restart came before the store was read.
        let after = std::sync::Arc::new(Away::default());
        let question = after.asks();
        after.heard("rerank", question, false);
        let task = kept(after.clone());
        until(&|| rule(&after, KIND) == Rule::NoLimit).await;
        assert_eq!(rule(&after, "rerank"), Rule::Hold);
        until(&|| read(&db).unwrap().unwrap().without_limit.len() == 1).await;
        task.abort();
    }
}
