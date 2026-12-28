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

/// Prints the waits themselves, so a test that compares a chat's whole state
/// before and after an operation also sees a retry wait that changed.
impl std::fmt::Debug for ReadWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.lock() {
            Ok(state) => std::fmt::Debug::fmt(&*state, f),
            Err(poisoned) => std::fmt::Debug::fmt(&**poisoned.get_ref(), f),
        }
    }
}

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
    retry_deadline: Mutex<Option<Instant>>,
}

impl<'a, C> Reader<'a, C> {
    fn new(client: &'a C, wait: ReadWaitHandle, foreground: bool) -> Self {
        Self {
            client,
            wait,
            foreground,
            inside: false,
            disposition: AtomicU8::new(0),
            retry_deadline: Mutex::new(None),
        }
    }

    pub(crate) fn wait_logged(&self) -> bool {
        self.disposition.load(Ordering::Relaxed) != 0
    }

    pub(crate) fn skipped(&self) -> bool {
        self.disposition.load(Ordering::Relaxed) == SKIPPED
    }

    /// Time left on the last read's retry instruction, if there was one.
    pub(crate) fn retry_remaining(&self) -> Option<Duration> {
        self.retry_deadline
            .lock()
            .unwrap()
            .map(|until| until.saturating_duration_since(Instant::now()))
    }

    async fn read<T>(
        &self,
        session: &SessionRef,
        operation: Operation,
        call: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        self.disposition.store(0, Ordering::Relaxed);
        *self.retry_deadline.lock().unwrap() = None;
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
                    *self.retry_deadline.lock().unwrap() = Some(*until);
                    return Err(error.clone());
                }
            }
            slot.generation
        };
        // Never hold the lock over a runner call. A stale success cannot
        // clear a newer wait, but a stale error with a retry time can extend it.
        drop(state);
        let answer = call.await;
        if let Some(state) = self.wait.0.upgrade() {
            let slot = &mut state.lock().unwrap().slots[operation as usize];
            match &answer {
                Ok(_) if slot.generation == generation => slot.wait = None,
                Err(error) => {
                    if let Some((cause, retry_after_ms)) = retry_hint(error) {
                        let retry_at = Instant::now() + Duration::from_millis(retry_after_ms);
                        if slot.generation == generation {
                            slot.generation += 1;
                            slot.wait = Some((retry_at, error.clone()));
                        } else if let Some((until, held_error)) = &mut slot.wait {
                            if retry_at > *until {
                                *until = retry_at;
                                *held_error = error.clone();
                                // A read may already have started after the
                                // previous deadline expired. Its success must
                                // not clear the extended wait.
                                slot.generation += 1;
                            }
                        } else {
                            *self.retry_deadline.lock().unwrap() = Some(retry_at);
                            return answer;
                        }
                        *self.retry_deadline.lock().unwrap() =
                            slot.wait.as_ref().map(|wait| wait.0);
                        self.disposition.store(LOGGED, Ordering::Relaxed);
                        tracing::warn!(
                            session = %session.session,
                            operation = operation.name(),
                            cause = %log_cause(cause),
                            retry_after_ms,
                            ?retry_at,
                            "ck-mc: session: waiting to retry a runner read"
                        );
                    }
                }
                _ => {}
            }
        }
        answer
    }
}

fn log_cause(cause: &str) -> String {
    let mut output = String::new();
    let mut remaining = 64;
    for (index, ch) in cause.char_indices() {
        let escaped = ch.escape_debug();
        let width = escaped.clone().count();
        // Budget the rendered characters, including the marker, without
        // cutting an escape sequence in half.
        let more = index + ch.len_utf8() < cause.len();
        if width + usize::from(more) > remaining {
            output.push('…');
            break;
        }
        output.extend(escaped);
        remaining -= width;
    }
    output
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

    fn failure_logged(&self) -> bool {
        self.wait_logged()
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

    #[tokio::test(start_paused = true)]
    async fn concurrent_refusals_keep_the_later_deadline_in_either_order() {
        for [first_ms, second_ms] in [[1_000, 10_000], [10_000, 1_000]] {
            let capture = crate::test_log::capture();
            let state = ReadWait::default();
            let first = state.reader(&());
            let second = state.handle().reader(&());
            let session = SessionRef::new("test", "mock", "one");
            let op = Operation::Entries;
            let now = Instant::now();
            let timed = |ms| {
                let mut error = ClientError::refused(codes::TRANSIENT, format!("wait {ms}"));
                error.detail = Some(serde_json::json!({"retry_after_ms": ms}));
                error
            };
            let (started, ready) = tokio::sync::oneshot::channel();
            let (finish, held) = tokio::sync::oneshot::channel();
            let (second_answer, ()) = tokio::join!(
                second.read::<()>(&session, op, async {
                    started.send(()).unwrap();
                    held.await.unwrap();
                    Err(timed(second_ms))
                }),
                async {
                    ready.await.unwrap();
                    assert_eq!(
                        first
                            .read::<()>(&session, op, async { Err(timed(first_ms)) })
                            .await,
                        Err(timed(first_ms))
                    );
                    finish.send(()).unwrap();
                },
            );
            assert_eq!(second_answer, Err(timed(second_ms)));
            assert_eq!(
                state.0.lock().unwrap().slots[op as usize].wait,
                Some((now + Duration::from_secs(10), timed(10_000))),
                "response order: {first_ms}, {second_ms}"
            );
            assert!(second.wait_logged());
            let logs = capture.text();
            assert_eq!(
                logs.matches("waiting to retry a runner read").count(),
                2,
                "{logs}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_admitted_at_expiry_cannot_clear_a_concurrent_extension() {
        let state = ReadWait::default();
        let older = state.handle().reader(&());
        let worker = state.reader(&());
        let session = SessionRef::new("test", "mock", "one");
        let op = Operation::Entries;
        let mut long = refused();
        long.detail.as_mut().unwrap()["retry_after_ms"] = 10_000.into();
        let (old_started, old_ready) = tokio::sync::oneshot::channel();
        let (finish_old, hold_old) = tokio::sync::oneshot::channel();
        let (old_done, merged) = tokio::sync::oneshot::channel();
        let (new_started, new_ready) = tokio::sync::oneshot::channel();
        let (finish_new, hold_new) = tokio::sync::oneshot::channel();
        let (old_answer, new_answer, ()) = tokio::join!(
            async {
                let answer = older
                    .read::<()>(&session, op, async {
                        old_started.send(()).unwrap();
                        hold_old.await.unwrap();
                        Err(long.clone())
                    })
                    .await;
                old_done.send(()).unwrap();
                answer
            },
            async {
                old_ready.await.unwrap();
                assert_eq!(
                    worker
                        .read::<()>(&session, op, async { Err(refused()) })
                        .await,
                    Err(refused())
                );
                tokio::time::advance(Duration::from_secs(1)).await;
                worker
                    .read(&session, op, async {
                        new_started.send(()).unwrap();
                        hold_new.await.unwrap();
                        Ok(1)
                    })
                    .await
            },
            async {
                new_ready.await.unwrap();
                finish_old.send(()).unwrap();
                merged.await.unwrap();
                finish_new.send(()).unwrap();
            },
        );
        assert_eq!(old_answer, Err(long.clone()));
        assert_eq!(new_answer, Ok(1));
        assert_eq!(
            worker
                .read::<()>(&session, op, async { panic!("the extension was cleared") })
                .await,
            Err(long)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_refusal_after_a_successful_setup_cannot_create_a_wait() {
        let state = ReadWait::default();
        let worker = state.reader(&());
        let background = state.handle().reader(&());
        let session = SessionRef::new("test", "mock", "one");
        let op = Operation::Entries;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, held) = tokio::sync::oneshot::channel();
        let (answer, ()) = tokio::join!(
            background.read::<()>(&session, op, async {
                started.send(()).unwrap();
                held.await.unwrap();
                Err(refused())
            }),
            async {
                ready.await.unwrap();
                state.begin_setup();
                assert_eq!(worker.read(&session, op, async { Ok(1) }).await, Ok(1));
                state.end_setup();
                finish.send(()).unwrap();
            },
        );
        assert_eq!(answer, Err(refused()));
        assert!(!background.wait_logged());
        assert_eq!(worker.read(&session, op, async { Ok(2) }).await, Ok(2));
    }

    #[tokio::test(start_paused = true)]
    async fn runner_cause_is_escaped_and_bounded_in_the_wait_log() {
        let capture = crate::test_log::capture();
        let state = ReadWait::default();
        let reader = state.reader(&());
        let session = SessionRef::new("test", "mock", "one");
        let cause = format!(
            "runner-line-one\nRunner index does not match the window.\x1b{}",
            "x".repeat(16 * 1024)
        );
        let mut error = refused();
        let detail = error.detail.as_mut().unwrap();
        detail["cause"] = cause.into();
        detail["runner_private"] = "OTHER_DETAIL_SENTINEL".into();
        let _ = reader
            .read::<()>(&session, Operation::Entries, async { Err(error) })
            .await;
        let log = capture.text();
        assert_eq!(log.lines().count(), 1);
        let field = log.split_once("cause=").unwrap().1;
        let value = field.split_once(" retry_after_ms=").unwrap().0;
        assert!(value.starts_with(r"runner-line-one\nRunner index"));
        assert!(value.contains(r"\u{1b}"));
        assert!(value.ends_with('…'));
        assert!(value.chars().count() <= 64);
        assert!(!log.contains("xxxxxxxx"));
        assert!(!log.contains("OTHER_DETAIL_SENTINEL"));
    }

    #[test]
    fn runner_cause_uses_character_boundaries_and_whole_escapes() {
        let exact = "界".repeat(64);
        assert_eq!(log_cause(&exact), exact);
        assert_eq!(log_cause(&(exact + "界")), format!("{}…", "界".repeat(63)));
        assert_eq!(
            log_cause(&format!("{}\n", "a".repeat(63))),
            format!("{}…", "a".repeat(63))
        );
        assert_eq!(log_cause("\r\t\0\u{2028}"), r"\r\t\0\u{2028}");
    }
}
