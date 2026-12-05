//! A runner's retry instruction belongs to one chat and one read operation.

use super::{ClientError, EntryReader, ReadPage, ReadRequest, RunnerClient, SessionRef};
use cortexkit_role_compaction::{view::AppliedViewAnswer, wire::codes};
use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::time::Instant;

const MAX_WAIT_MS: u64 = 10 * 60 * 1000;
const LOGGED: u8 = 1;
const SKIPPED: u8 = 2;

/// A transcript read waits apart by where it reads: `Entries` for any read
/// that may reach the cut message or history before it (a runner can refuse
/// those while it still serves its window), `EntriesInside` for a read that
/// asks only for entries after the cut message. A refusal of one never holds
/// the other.
#[derive(Clone, Copy)]
enum Operation {
    Entries,
    AppliedView,
    EntriesInside,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Entries | Self::EntriesInside => "session.entries",
            Self::AppliedView => "session.applied_view",
        }
    }
}

#[derive(Debug, Default)]
struct State {
    slots: [Slot; 3],
}

#[derive(Debug, Default)]
struct Slot {
    generation: u64,
    wait: Option<(Instant, ClientError)>,
    setup_probe: bool,
}

#[derive(Clone, Default)]
pub(crate) struct ReadWait(Arc<Mutex<State>>);

/// Background reads use the same wait without keeping it alive after eviction.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReadWaitHandle(Weak<Mutex<State>>);

impl ReadWait {
    pub(crate) fn begin_setup(&self) {
        for slot in &mut self.0.lock().unwrap().slots {
            slot.setup_probe = true;
        }
    }

    pub(crate) fn end_setup(&self) {
        for slot in &mut self.0.lock().unwrap().slots {
            slot.setup_probe = false;
        }
    }

    pub(crate) fn handle(&self) -> ReadWaitHandle {
        ReadWaitHandle(Arc::downgrade(&self.0))
    }

    pub(crate) fn reader<'a, C>(&self, client: &'a C) -> Reader<'a, C> {
        Reader::new(client, self.handle(), true)
    }

    /// A reader for transcript reads that ask only for entries after the cut
    /// message, which wait apart from every other transcript read.
    pub(crate) fn inside_reader<'a, C>(&self, client: &'a C) -> Reader<'a, C> {
        let mut reader = self.reader(client);
        reader.inside = true;
        reader
    }
}

impl ReadWaitHandle {
    pub(crate) fn reader<'a, C>(&self, client: &'a C) -> Reader<'a, C> {
        Reader::new(client, self.clone(), false)
    }
}

pub(crate) struct Reader<'a, C> {
    client: &'a C,
    wait: ReadWaitHandle,
    foreground: bool,
    inside: bool,
    disposition: AtomicU8,
}

impl<'a, C> Reader<'a, C> {
    fn new(client: &'a C, wait: ReadWaitHandle, foreground: bool) -> Self {
        Self {
            client,
            wait,
            foreground,
            inside: false,
            disposition: AtomicU8::new(0),
        }
    }

    pub(crate) fn wait_logged(&self) -> bool {
        self.disposition.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn skipped(&self) -> bool {
        self.disposition.load(Ordering::Relaxed) == SKIPPED
    }

    async fn read<T>(
        &self,
        session: &SessionRef,
        operation: Operation,
        call: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        self.disposition.store(0, Ordering::Relaxed);
        let Some(state) = self.wait.0.upgrade() else {
            return call.await;
        };
        let generation = {
            let slot = &mut state.lock().unwrap().slots[operation as usize];
            if self.foreground && std::mem::take(&mut slot.setup_probe) {
                // A Setup may follow a runner restart. Give its first read of
                // each needed operation a fresh answer, even during a wait.
                slot.generation += 1;
                slot.wait = None;
            } else if let Some((until, error)) = &slot.wait {
                if Instant::now() < *until {
                    self.disposition.store(SKIPPED, Ordering::Relaxed);
                    return Err(error.clone());
                }
            }
            slot.generation
        };
        // Never hold the lock over a runner call. An older in-flight reply
        // must not replace a wait that was set while that call was outstanding.
        drop(state);
        let answer = call.await;
        if let Some(state) = self.wait.0.upgrade() {
            let slot = &mut state.lock().unwrap().slots[operation as usize];
            if slot.generation == generation {
                match &answer {
                    Ok(_) => slot.wait = None,
                    Err(error) => {
                        if let Some((cause, retry_after_ms)) = retry_hint(error) {
                            let retry_at = Instant::now() + Duration::from_millis(retry_after_ms);
                            slot.generation += 1;
                            slot.wait = Some((retry_at, error.clone()));
                            self.disposition.store(LOGGED, Ordering::Relaxed);
                            tracing::warn!(
                                session = %session.session,
                                operation = operation.name(),
                                %cause,
                                retry_after_ms,
                                ?retry_at,
                                "ck-mc: session: waiting to retry a runner read"
                            );
                        }
                    }
                }
            } else if retry_hint_is_held(&answer, slot) {
                self.disposition.store(LOGGED, Ordering::Relaxed);
            }
        }
        answer
    }
}

fn retry_hint_is_held<T>(answer: &Result<T, ClientError>, slot: &Slot) -> bool {
    slot.wait.is_some()
        && answer
            .as_ref()
            .is_err_and(|error| retry_hint(error).is_some())
}

fn retry_hint(error: &ClientError) -> Option<(&str, u64)> {
    if error.code.as_deref() != Some(codes::TRANSIENT) {
        return None;
    }
    let detail = error.detail.as_ref()?;
    let delay = detail.get("retry_after_ms")?.as_u64()?;
    let cause = detail.get("cause").and_then(serde_json::Value::as_str);
    Some((cause.unwrap_or("unknown"), delay.min(MAX_WAIT_MS)))
}

impl<C: RunnerClient> EntryReader for Reader<'_, C> {
    async fn read_entries(
        &self,
        session: &SessionRef,
        request: ReadRequest,
    ) -> Result<ReadPage, ClientError> {
        let operation = if self.inside {
            Operation::EntriesInside
        } else {
            Operation::Entries
        };
        self.read(session, operation, async {
            self.client.read(session, request).await
        })
        .await
    }
}

impl<C: RunnerClient> Reader<'_, C> {
    pub(crate) async fn applied_view(
        &self,
        session: &SessionRef,
    ) -> Result<AppliedViewAnswer, ClientError> {
        self.read(session, Operation::AppliedView, async {
            self.client.applied_view(session).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused() -> ClientError {
        let mut error = ClientError::refused(codes::TRANSIENT, "cut unavailable");
        error.detail = Some(serde_json::json!({"cause":"index_mismatch", "retry_after_ms": 1000}));
        error
    }

    #[tokio::test(start_paused = true)]
    async fn read_wait_replays_the_error_and_success_clears_the_expired_wait() {
        let state = ReadWait::default();
        let reader = state.reader(&());
        let session = SessionRef::new("test", "mock", "one");
        let op = Operation::Entries;
        let error = refused();
        assert_eq!(
            reader
                .read::<()>(&session, op, async { Err(error.clone()) })
                .await,
            Err(error.clone())
        );
        let other = ReadWait::default();
        assert_eq!(
            other.reader(&()).read(&session, op, async { Ok(1) }).await,
            Ok(1)
        );
        let replay = reader
            .read::<()>(&session, op, async { panic!("a delayed read was sent") })
            .await;
        assert_eq!(replay, Err(error));
        assert!(reader.skipped());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(reader.read(&session, op, async { Ok(2) }).await, Ok(2));
        assert!(state.0.lock().unwrap().slots[op as usize].wait.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn read_wait_setup_probe_is_reserved_for_the_worker_and_consumed_once() {
        let state = ReadWait::default();
        let foreground = state.reader(&());
        let background = state.handle().reader(&());
        let session = SessionRef::new("test", "mock", "one");
        let op = Operation::Entries;
        let _ = foreground
            .read::<()>(&session, op, async { Err(refused()) })
            .await;
        state.begin_setup();
        let _ = background
            .read::<()>(&session, op, async {
                panic!("a background job took the Setup probe")
            })
            .await;
        assert!(background.skipped());
        let _ = foreground
            .read::<()>(&session, op, async { Err(refused()) })
            .await;
        assert!(!foreground.skipped());
        let _ = foreground
            .read::<()>(&session, op, async {
                panic!("a new refusal allowed a second Setup probe")
            })
            .await;
        assert!(foreground.skipped());
        drop(state);
        assert_eq!(background.read(&session, op, async { Ok(1) }).await, Ok(1));
    }

    #[tokio::test(start_paused = true)]
    async fn read_wait_unused_setup_probe_expires_with_setup() {
        let state = ReadWait::default();
        let reader = state.reader(&());
        let session = SessionRef::new("test", "mock", "one");
        let op = Operation::AppliedView;
        let _ = reader
            .read::<()>(&session, op, async { Err(refused()) })
            .await;
        state.begin_setup();
        state.end_setup();
        let answer = reader
            .read::<()>(&session, op, async {
                panic!("a later job took the Setup probe")
            })
            .await;
        assert_eq!(answer, Err(refused()));
    }

    #[tokio::test(start_paused = true)]
    async fn read_wait_does_not_clear_a_new_refusal_with_an_older_in_flight_success() {
        let state = ReadWait::default();
        let foreground = state.reader(&());
        let background = state.handle().reader(&());
        let session = SessionRef::new("test", "mock", "one");
        let op = Operation::Entries;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, held) = tokio::sync::oneshot::channel();
        let (old_answer, ()) = tokio::join!(
            background.read(&session, op, async {
                started.send(()).unwrap();
                held.await.unwrap();
                Ok(1)
            }),
            async {
                ready.await.unwrap();
                let _ = foreground
                    .read::<()>(&session, op, async { Err(refused()) })
                    .await;
                finish.send(()).unwrap();
            },
        );
        assert_eq!(old_answer, Ok(1));
        assert_eq!(
            foreground
                .read::<()>(&session, op, async {
                    panic!("an older answer cleared the wait")
                })
                .await,
            Err(refused())
        );
    }
}
