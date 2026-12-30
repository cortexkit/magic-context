//! What a module process does, in order, before it serves: one function that
//! `main.rs` and the tests' restart both call, so a test cannot start a
//! module in a shorter order than the real start and miss a step that the
//! real start treats as fatal.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mc_db::startup_error::{StartupError, StoreFile};
use rusqlite::Connection;

use crate::agent_data::Journal;
use crate::client::RunnerClient;
use crate::context_db::{ContextDb, CONTEXT_BUSY_TIMEOUT};
use crate::module::Module;
use crate::routing::Router;

const START_BUSY_LIMIT: Duration = Duration::from_secs(30);

/// Start a module over the stores at `context_path`:
///
/// 1. settle the retire's fence before anything writes: an earlier
///    process's fence goes once no delete is unfinished, and is made
///    complete while one is;
/// 2. release the earlier process's unanswered second turns and keep those
///    whose reply was saved, for their chats to apply; clear expired spending
///    restrictions;
/// 3. read the move journal, so a session a move holds is refused from the
///    first request on, and name the sessions it holds;
/// 4. delete the files of cuts that ended ([`crate::agent_data::source::sweep`])
///    and the copies of damaged summaries whose chats are gone;
/// 5. build the module with `build`, which gets the store and the journal;
/// 6. hold in the move Gate every chat a retire closed.
///
/// An error stops startup before any request can be served.
///
/// Installs a move started before a crash are finished after this, by the
/// caller ([`Module::spawn_move_recovery`] in `main.rs`, which runs it once
/// the module is registered with the daemon, since recovery may call other
/// modules).
pub fn start<C: RunnerClient + Router + Send + Sync + 'static>(
    db: ContextDb,
    context_path: &Path,
    agent_data: bool,
    build: impl FnOnce(ContextDb, Arc<Journal>) -> Module<C>,
) -> Result<Module<C>, String> {
    start_with_busy_limit(db, context_path, agent_data, build, START_BUSY_LIMIT)
}

pub fn start_for_serve<C: RunnerClient + Router + Send + Sync + 'static>(
    db: ContextDb,
    context_path: &Path,
    agent_data: bool,
    build: impl FnOnce(ContextDb, Arc<Journal>) -> Result<Module<C>, StartupError>,
) -> Result<Module<C>, StartupError> {
    start_inner(db, context_path, agent_data, build, START_BUSY_LIMIT)
}

/// Same startup as [`start`], with a shorter busy budget for tests of refusal.
#[doc(hidden)]
pub fn start_with_busy_limit<C: RunnerClient + Router + Send + Sync + 'static>(
    db: ContextDb,
    context_path: &Path,
    agent_data: bool,
    build: impl FnOnce(ContextDb, Arc<Journal>) -> Module<C>,
    busy_limit: Duration,
) -> Result<Module<C>, String> {
    start_inner(
        db,
        context_path,
        agent_data,
        |db, journal| {
            let module = build(db, journal);
            if let Err(error) = module.hold_closed_chats_for_start() {
                tracing::error!(%error, "ck-mc: retire: the module does not serve");
                return Err(error);
            }
            Ok(module)
        },
        busy_limit,
    )
    .map_err(|error| error.to_string())
}

fn start_inner<C: RunnerClient + Router + Send + Sync + 'static>(
    db: ContextDb,
    context_path: &Path,
    agent_data: bool,
    build: impl FnOnce(ContextDb, Arc<Journal>) -> Result<Module<C>, StartupError>,
    busy_limit: Duration,
) -> Result<Module<C>, StartupError> {
    let deadline = Instant::now() + busy_limit;
    let wait = |conn: &mut Connection| {
        conn.busy_timeout(deadline.saturating_duration_since(Instant::now()))
    };
    match db.with_connection(|conn| {
        wait(conn)?;
        crate::context_migrations::retire_114::settle(conn)
    }) {
        Ok(fence) => tracing::debug!(?fence, "ck-mc: retire: fence settled at start"),
        Err(error) => {
            if let Some(damage) = StoreFile::Context.damage(&error) {
                return Err(damage.into());
            }
            tracing::error!(%error, "ck-mc: retire: the fence could not be settled at start; the module does not serve");
            return Err(format!(
                "the retire's fence could not be settled at start; the module does not serve: {error}"
            ).into());
        }
    }
    db.with_connection(|conn| {
        wait(conn)?;
        crate::summary::two_pass::turn_two::release_at_restart(conn)?;
        // Housekeeping only: a record is checked for its end when it is read,
        // too, so a failure here doesn't keep the module from serving.
        let _ = mc_db::spend_restrictions::prune_expired(
            conn,
            crate::summary::account_wait::now_ms(),
        );
        conn.busy_timeout(CONTEXT_BUSY_TIMEOUT)
    })
    .map_err(|error| StoreFile::Context.sqlite(error, |error| format!("earlier-process turn-two stages could not be released at start; the module does not serve: {error}")))?;
    let journal = Arc::new(Journal::load(crate::agent_data::journal::path(
        context_path,
    )));
    if let Some(contents) = journal.contents() {
        db.with_connection(|conn| crate::agent_data::outgoing::reconcile(conn, &contents))
            .map_err(|error| StoreFile::Context.sqlite(error, |error| error.to_string()))?;
    }
    journal.log_held(agent_data);
    crate::agent_data::source::sweep(context_path, &journal);
    crate::context_db::damaged_summaries::sweep(context_path, damaged_chat_gone);
    build(db, journal)
}

/// Whether nothing is left of the chat here, under the name it had when the
/// copy was made or one it got since by moving to another harness.
pub(crate) fn damaged_chat_gone(conn: &Connection, harness: &str, session: &str) -> bool {
    let mut name = (harness.to_owned(), session.to_owned());
    let mut seen = std::collections::BTreeSet::new();
    while seen.insert(name.clone()) {
        if !crate::agent_data::source::chat_gone(conn, &name.0, &name.1) {
            return false;
        }
        match crate::retire::move_records::left_for(conn, &name.0, &name.1) {
            Ok(Some(next)) => name = next,
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_db::spend_restrictions::{Key, Limit, Record};

    #[tokio::test]
    async fn start_clears_expired_spend_restrictions_without_dropping_live_ones() {
        use crate::transport::SubcRunnerClient;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        let expired = Key::summary("pi", "expired");
        let live = Key::stretch("pi", "live", 1);
        let now = crate::summary::account_wait::now_ms();
        let record = |reset| Record {
            limit: Limit {
                scope: "overall".into(),
                id: None,
                period: "day".into(),
                resets_at_ms: reset,
                room_nanos: 0,
            },
            asked_at_ms: None,
        };
        expired
            .save(&db, &record(now as u64 - 1), now - 60_000)
            .unwrap();
        live.save(&db, &record(now as u64 + 3_600_000), now - 60_000)
            .unwrap();
        drop(db);

        start(
            ContextDb::open(&path).unwrap(),
            &path,
            false,
            |db, journal| {
                assert!(expired.get(&db).unwrap().is_none());
                assert!(live.get(&db).unwrap().is_some());
                Module::with_journal(
                    SubcRunnerClient::new(
                        dir.path().join("connection.json"),
                        Arc::new(
                            crate::child_scopes::ChildScopes::open("magic-context", &path).unwrap(),
                        ),
                    ),
                    crate::config::Config::Files(crate::config::Loader::with_user_path(
                        dir.path().join("settings.json"),
                    )),
                    Some(db),
                    None,
                    journal,
                    false,
                )
            },
        )
        .unwrap();
    }
}
