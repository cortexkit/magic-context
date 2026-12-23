//! The view a harness switch's wrap-up hands to the runner, from the chat's
//! worker.

use super::*;

/// Hand over the view that shows the chat's summaries, when one is due, and
/// end the switch's wrap-up that waited for it. Nothing happens while a move
/// holds the chat: whoever moves it owns it, and a wrap-up still waiting is
/// found again after a move that was called off.
pub(super) async fn hand_over<C: RunnerClient + Router + Send + Sync + 'static>(
    inner: &Inner<C>,
    own: &mpsc::WeakUnboundedSender<Job>,
    session: &mut Session,
    settings: &Settings,
) {
    let key = session.key().clone();
    let gate = inner.journal.gate();
    if !(session.switch_view_pending() || session.switch_view_due())
        || gate.check(&key).is_err()
        || gate.switch_runs(&key.harness, &key.session)
    {
        return;
    }
    // A chat restored from its saved state had no Setup in this process, and
    // only a Setup's reads load the whole memory context: without them the new
    // history head would leave out the memories of the chat's workspace, or of
    // the agent whose chat it is.
    if session.lacks_setup_memory_context() {
        let route = session.saved_route();
        let features = session.features();
        project_packs::ensure(inner, &route, session, Some(features), own).await;
    }
    session
        .hand_over_switch_view(inner.client.as_ref(), settings)
        .await;
}
