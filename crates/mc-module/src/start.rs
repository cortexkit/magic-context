//! What a module process does, in order, before it serves: one function that
//! `main.rs` and the tests' restart both call, so a test cannot start a
//! module in a shorter order than the real start and miss a step that the
//! real start treats as fatal.

use std::path::Path;
use std::sync::Arc;

use crate::agent_data::Journal;
use crate::client::RunnerClient;
use crate::context_db::ContextDb;
use crate::module::Module;
use crate::routing::Router;

/// Start a module over the stores at `context_path`:
///
/// 1. settle the retire's fence before anything writes: an earlier
///    process's fence goes once no delete is unfinished, and is made
///    complete while one is;
/// 2. read the move journal, so a session a move holds is refused from the
///    first request on, and name the sessions it holds;
/// 3. delete the files of cuts that ended ([`crate::agent_data::source::sweep`]);
/// 4. build the module with `build`, which gets the store and the journal;
/// 5. hold in the move Gate every chat a retire closed.
///
/// `Err` from step 1 or 5 means the module must not serve: a fence that
/// can't be settled may leave a chat being deleted open to writes, and an
/// unread list of closed chats may name any chat.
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
    match db.settle_retire_fence() {
        Ok(fence) => tracing::debug!(?fence, "ck-mc: retire: fence settled at start"),
        Err(error) => {
            tracing::error!(%error, "ck-mc: retire: the fence could not be settled at start; the module does not serve");
            return Err(format!(
                "the retire's fence could not be settled at start: {error}"
            ));
        }
    }
    let journal = Arc::new(Journal::load(crate::agent_data::journal::path(
        context_path,
    )));
    if let Some(contents) = journal.contents() {
        db.with_connection(|conn| crate::agent_data::outgoing::reconcile(conn, &contents))?;
    }
    journal.log_held(agent_data);
    crate::agent_data::source::sweep(context_path, &journal);
    let module = build(db, journal);
    if let Err(error) = module.hold_closed_chats() {
        tracing::error!(%error, "ck-mc: retire: the module does not serve");
        return Err(error);
    }
    Ok(module)
}
