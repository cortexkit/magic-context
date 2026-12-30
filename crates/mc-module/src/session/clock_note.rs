//! The clock note a pass sends ([`crate::clock_note`]).

use super::*;

impl Session {
    /// Send the clock note when this notice finds the model on a tool turn
    /// and a note is due, to a runner that renders datetime templates.
    pub(super) async fn send_clock_note_if_due<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
    ) {
        let Some(interval_ms) = settings.clock_note else {
            return;
        };
        let now_ms = crate::clock_note::now_ms();
        if !self.clock_note.due(now_ms, interval_ms) || !self.on_tool_turn() {
            return;
        }
        let Some(modes) = client.clock_note_delivery(&self.key).await else {
            return;
        };
        let Some(reply) = self
            .dispatch_clock_note(client, modes, now_ms, now_ms.saturating_add(interval_ms))
            .await
        else {
            return;
        };
        match reply {
            Ok(_) => self.clock_note.last_sent_ms = Some(now_ms),
            Err(error) if crate::clock_note::plan_lacks_template(&error) => {
                tracing::info!(
                    session = %self.key.session,
                    "ck-mc: session: the runner refused the clock note because the session's plan holds no clock template; none is sent until the next Setup"
                );
                self.clock_note.refused = true;
            }
            Err(error) => {
                if error.code.as_deref() == Some(crate::client::OUTCOME_UNKNOWN) {
                    // This note may already have arrived; wait for the next regular note.
                    self.clock_note.last_sent_ms = Some(now_ms);
                }
                tracing::warn!(
                    session = %self.key.session,
                    ?error,
                    "ck-mc: session: session.send of the clock note failed"
                );
            }
        }
    }

    /// Whether the newest message is the model's own, with a tool call whose
    /// result the next request sends for the first time.
    fn on_tool_turn(&self) -> bool {
        self.newest_reply_calls_tool() == Some(true)
    }

    /// Whether the newest message is an answer that calls no tool. The turn is
    /// over then, also while the runner's event about its end is on the way.
    pub(super) fn turn_is_over(&self) -> bool {
        self.newest_reply_calls_tool() == Some(false)
    }

    /// `None` when the newest message isn't the model's own. A turn-scoped
    /// system message the runner delivered after it doesn't count as newer.
    fn newest_reply_calls_tool(&self) -> Option<bool> {
        let newest = self.index.entries().iter().rev().find(|entry| {
            entry.role != cortexkit_role_compaction::read::Role::System
                && !crate::neutral::is_absent_from_request(entry)
        })?;
        (newest.role == cortexkit_role_compaction::read::Role::Assistant).then(|| {
            crate::neutral::carried_parts(newest).any(|part| matches!(part.body, PartBody::Tool(_)))
        })
    }
}
