//! Drain deletion work outside request handlers, including after a restart.

use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use mc_db::side_chats::{self, Release, DAY_MS};

use super::Module;
use crate::{client::ClientError, context_db::ContextDb, transport::SubcRunnerClient};

const POLL: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const FAST_MS: i64 = 9 * DAY_MS;
const DEADLINE_MS: i64 = 90 * DAY_MS;
const HOUR_MS: i64 = 60 * 60 * 1000;

impl Module<SubcRunnerClient> {
    pub fn spawn_side_chat_releases(&self) -> Option<tokio::task::JoinHandle<()>> {
        let db = self.inner.db.clone()?;
        let client = self.inner.client.clone();
        Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(error) = drain(&db, &*client, crate::memory_writes::now_ms).await {
                    tracing::warn!(%error, "ck-mc: could not drain the side chat release queue");
                }
            }
        }))
    }
}

pub(crate) trait ReleaseClient: Sync {
    /// Success means either a terminal release response or a confirmed lack
    /// of the retention capability. Transport and operation refusals retry.
    fn release_side_chat(
        &self,
        chat: &SessionRef,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;
}

use std::future::Future;

pub(crate) async fn drain(
    db: &ContextDb,
    client: &impl ReleaseClient,
    now: impl Fn() -> i64,
) -> rusqlite::Result<()> {
    let mut released = 0_usize;
    for release in db.with_connection(|conn| side_chats::due(conn, now(), 32))? {
        if db.with_connection(|conn| side_chats::recorded_as_chat(conn, &release.chat))? {
            db.with_connection(|conn| side_chats::settled(conn, &release))?;
            continue;
        }
        let deadline = release.enqueued_at_ms.saturating_add(DEADLINE_MS);
        if now() >= deadline {
            if db.with_connection(|conn| side_chats::settled(conn, &release))? {
                tracing::error!(runner = %release.chat.runner, harness = %release.chat.harness,
                    session = %release.chat.session,
                    "ck-mc: gave up releasing a side chat; it may still be on the runner");
            }
            continue;
        }
        let done = tokio::time::timeout(CALL_TIMEOUT, client.release_side_chat(&release.chat))
            .await
            .is_ok_and(|reply| reply.is_ok());
        if done {
            db.with_connection(|conn| side_chats::settled(conn, &release))?;
            released += 1;
        } else {
            db.with_connection(|conn| {
                side_chats::retry_at(conn, &release, retry_time(&release, now()))
            })?;
        }
    }
    if released > 0 {
        tracing::info!(
            released,
            "ck-mc: released side chats that may hold deleted text"
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "side_chat_release_tests.rs"]
mod tests;

fn retry_time(release: &Release, now: i64) -> i64 {
    let fast_until = release.enqueued_at_ms.saturating_add(FAST_MS);
    let deadline = release.enqueued_at_ms.saturating_add(DEADLINE_MS);
    if now < fast_until {
        let delay = (5_000 * (1_i64 << release.attempts.min(10))).min(HOUR_MS);
        now.saturating_add(delay).min(fast_until)
    } else {
        now.saturating_add(DAY_MS).min(deadline)
    }
}
