//! A limit that the person set also holds while the Spending Tracker gives no
//! readable answer (budget contract, "When the owner is absent or slow").
//!
//! With each permission the tracker says in the member `limits` whether any
//! limit could apply to that kind of paid call at all. Its last answer to
//! that, and whether such a tracker is installed, decide while it is away.
//! Both are kept over a restart: an update restarts this module and the
//! tracker in the same minute.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use cortexkit_role_budget::{
    spend_check_action, CatalogAnswer, LastLimits, Limits, OwnerCatalog, SpendCheck,
    SpendCheckAction, Verdict,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use super::{RETRY_FIRST, RETRY_MAX};

const KEY: &str = "ck_mc_spending_limits";
pub(super) const EMBEDDING: &str = "embedding";

/// What a paid call does while the tracker gives no readable answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rule {
    /// The person has no limit that could apply.
    NoLimit,
    /// No tracker is installed that could say whether there is one.
    Unguarded,
    /// There may be a limit, and nobody can check it now.
    Hold,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Known {
    /// What `limits` said last, for each kind of paid call.
    limits: BTreeMap<String, LastLimits>,
    /// What the service last said about the tracker.
    tracker: Option<CatalogAnswer>,
    /// How many questions and answers there were: their order, which goes on
    /// after a restart.
    events: u64,
}

impl Known {
    fn word(&self, kind: &str) -> Option<&Limits> {
        self.limits.get(kind).and_then(LastLimits::word)
    }

    fn event(&mut self) -> u64 {
        self.events += 1;
        self.events
    }

    fn merge_legacy_retrieval(&mut self) -> bool {
        let Some(rerank) = self.limits.remove("rerank") else {
            return false;
        };
        let embedding = self.limits.entry(EMBEDDING.into()).or_default();
        // The tracker was asked about embedding for both calls. An old answer
        // that limits exist wins until the tracker next answers for that kind.
        if embedding.word().is_none() || rerank.word() == Some(&Limits::Set) {
            *embedding = rerank;
        }
        true
    }
}

#[derive(Debug, Default)]
pub(super) struct Away {
    known: Mutex<Known>,
    changed: Notify,
}

impl Away {
    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().expect("spending limits")
    }

    /// The number of a question that goes out now.
    pub(super) fn asks(&self) -> u64 {
        self.known().event()
    }

    /// The readable answer to the question with this number.
    pub(super) fn heard(
        &self,
        kind: &str,
        question: u64,
        verdict: &Verdict,
        limits: Option<Limits>,
    ) {
        let mut known = self.known();
        let now = known.event();
        // An answer with `limits` proves that such a tracker is installed.
        let installed = known.tracker == Some(CatalogAnswer::LimitsKnown);
        if limits.is_some() {
            known.tracker = Some(CatalogAnswer::LimitsKnown);
        }
        let last = known.limits.entry(kind.to_owned()).or_default();
        let before = last.word().cloned();
        last.observe(question, now, verdict, limits.clone());
        if last.word() != before.as_ref() || (limits.is_some() && !installed) {
            self.changed.notify_one();
        }
    }

    /// `tracker` is what the service says now; `None` when it can't say it,
    /// and then its last answer counts.
    pub(super) fn rule(&self, kind: &str, tracker: Option<CatalogAnswer>) -> Rule {
        let mut known = self.known();
        let catalog = match tracker {
            Some(tracker) => {
                if known.tracker.replace(tracker) != Some(tracker) {
                    self.changed.notify_one();
                }
                OwnerCatalog::Definite(tracker)
            }
            None => OwnerCatalog::IncompleteOrUnreachable {
                last: known.tracker,
            },
        };
        match spend_check_action(SpendCheck::NoReadableVerdict, catalog, known.word(kind)) {
            SpendCheckAction::GoOn if known.tracker == Some(CatalogAnswer::LimitsKnown) => {
                Rule::NoLimit
            }
            SpendCheckAction::GoOn => Rule::Unguarded,
            _ => Rule::Hold,
        }
    }

    /// Take over what the program knew before its restart, except for what
    /// this run of it has heard already.
    fn remember(&self, mut saved: Known) {
        if saved.merge_legacy_retrieval() {
            self.changed.notify_one();
        }
        let mut known = self.known();
        known.events = known.events.max(saved.events);
        for (kind, last) in saved.limits {
            let heard = known.limits.entry(kind).or_default();
            if heard.word().is_none() {
                *heard = last;
            } else if heard.word() != last.word() {
                self.changed.notify_one();
            }
        }
        match known.tracker {
            None => known.tracker = saved.tracker,
            now if now != saved.tracker => self.changed.notify_one(),
            _ => {}
        }
    }

    pub(super) async fn keep(&self, db: PathBuf) {
        if let Some(saved) = retried(&db, || (), |db, ()| read(db)).await {
            self.remember(saved);
        }
        loop {
            self.changed.notified().await;
            // What is known when a try starts, not when the first one did.
            let known = || serde_json::to_string(&*self.known()).expect("plain data");
            retried(&db, known, |db, known| write(db, &known)).await;
        }
    }
}

/// The store can be locked for a while; nothing waits for this.
async fn retried<I: Send + 'static, T: Send + 'static>(
    db: &Path,
    input: impl Fn() -> I,
    work: fn(&Path, I) -> rusqlite::Result<T>,
) -> T {
    let mut backoff = RETRY_FIRST;
    loop {
        let (db, input) = (db.to_owned(), input());
        let error = match tokio::task::spawn_blocking(move || work(&db, input)).await {
            Ok(Ok(done)) => return done,
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        if backoff == RETRY_FIRST {
            tracing::warn!(target: "mc_module::spend::away", %error, "ck-mc: what is known about spending limits could not be read or saved; trying again");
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

fn write(db: &Path, known: &str) -> rusqlite::Result<()> {
    open(db)?.execute(
        "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        (KEY, known),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIND: &str = EMBEDDING;
    const INSTALLED: Option<CatalogAnswer> = Some(CatalogAnswer::LimitsKnown);
    const MISSING: Option<CatalogAnswer> = Some(CatalogAnswer::CompleteWithoutProvider);

    fn allow() -> Verdict {
        Verdict::Allow {
            hold_id: None,
            hold_expires_at_ms: None,
        }
    }

    fn no_limit(away: &Away, kind: &str, question: u64) {
        away.heard(kind, question, &allow(), Some(Limits::None));
    }

    #[test]
    fn the_last_word_decides_only_where_a_tracker_that_says_it_is_installed() {
        let away = Away::default();
        // Nothing known yet, neither about limits nor about the tracker.
        assert_eq!(away.rule(KIND, None), Rule::Hold);
        assert_eq!(away.rule(KIND, INSTALLED), Rule::Hold);
        let question = away.asks();
        no_limit(&away, KIND, question);
        assert_eq!(away.rule(KIND, INSTALLED), Rule::NoLimit);
        assert_eq!(away.rule("summary", INSTALLED), Rule::Hold);
        assert_eq!(away.rule(KIND, MISSING), Rule::Unguarded);
        // The service doesn't answer: what it said last counts.
        assert_eq!(away.rule(KIND, None), Rule::Unguarded);
        assert_eq!(away.rule(KIND, INSTALLED), Rule::NoLimit);
        assert_eq!(away.rule(KIND, None), Rule::NoLimit);
        // An answer with `limits` proves that a tracker is installed again.
        assert_eq!(away.rule(KIND, MISSING), Rule::Unguarded);
        let question = away.asks();
        away.heard(KIND, question, &allow(), Some(Limits::Set));
        assert_eq!(away.rule(KIND, None), Rule::Hold);
    }

    #[test]
    fn an_answer_that_was_on_its_way_does_not_hide_a_new_limit() {
        let away = Away::default();
        let (first, second) = (away.asks(), away.asks());
        away.heard(KIND, second, &allow(), Some(Limits::Set));
        no_limit(&away, KIND, first);
        assert_eq!(away.rule(KIND, INSTALLED), Rule::Hold);
        let third = away.asks();
        no_limit(&away, KIND, third);
        assert_eq!(away.rule(KIND, INSTALLED), Rule::NoLimit);
    }

    #[test]
    fn conflicting_saved_retrieval_answers_hold_until_a_fresh_verdict() {
        for (first, second) in [("rerank", KIND), (KIND, "rerank")] {
            for (set, none) in [(first, second), (second, first)] {
                let old = Away::default();
                for kind in [first, second] {
                    let limits = if kind == set {
                        Limits::Set
                    } else {
                        Limits::None
                    };
                    old.heard(kind, old.asks(), &allow(), Some(limits));
                }
                let saved = serde_json::to_string(&*old.known()).unwrap();
                let away = Away::default();
                away.remember(serde_json::from_str(&saved).unwrap());
                assert_eq!(
                    away.rule(KIND, INSTALLED),
                    Rule::Hold,
                    "{set} set, {none} none"
                );
                no_limit(&away, KIND, away.asks());
                assert_eq!(away.rule(KIND, INSTALLED), Rule::NoLimit);
                assert!(!away.known().limits.contains_key("rerank"));
            }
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
        let saved = |kind, word| {
            read(&db)
                .unwrap()
                .is_some_and(|known| known.word(kind) == Some(&word) && known.tracker == INSTALLED)
        };

        let before = std::sync::Arc::new(Away::default());
        for kind in [KIND, "summary", "later"] {
            let question = before.asks();
            no_limit(&before, kind, question);
        }
        // A limit that shows after many questions.
        for _ in 0..100 {
            before.asks();
        }
        let question = before.asks();
        before.heard("later", question, &allow(), Some(Limits::Set));
        assert_eq!(before.rule(KIND, INSTALLED), Rule::NoLimit);
        let task = kept(before.clone());
        until(&|| saved(KIND, Limits::None) && saved("later", Limits::Set)).await;
        task.abort();

        // The first answer after the restart came before the store was read.
        let after = std::sync::Arc::new(Away::default());
        let question = after.asks();
        after.heard("summary", question, &allow(), Some(Limits::Set));
        let task = kept(after.clone());
        until(&|| rule(&after, KIND) == Rule::NoLimit).await;
        assert_eq!(rule(&after, "summary"), Rule::Hold);
        until(&|| saved("summary", Limits::Set)).await;
        // The count of questions goes on, so a new answer isn't taken for an old one.
        assert_eq!(rule(&after, "later"), Rule::Hold);
        let question = after.asks();
        no_limit(&after, "later", question);
        assert_eq!(rule(&after, "later"), Rule::NoLimit);
        until(&|| saved("later", Limits::None)).await;
        task.abort();
    }
}
