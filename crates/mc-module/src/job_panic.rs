//! Panics in work that runs on a task of its own. A panic ends only that
//! task, so whoever waits for the work to end has to learn that it did:
//! otherwise one failed job keeps a chat or a project busy until the module
//! restarts.

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::task::{Context, Poll};

/// Work whose panic ends only itself; see [`catch`].
pub(crate) struct Caught<'a, T>(Pin<Box<dyn Future<Output = T> + Send + 'a>>);

impl<T> Future for Caught<'_, T> {
    type Output = Option<T>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<T>> {
        match catch_unwind(AssertUnwindSafe(|| self.0.as_mut().poll(context))) {
            Ok(polled) => polled.map(Some),
            Err(_) => Poll::Ready(None),
        }
    }
}

/// The result of `work`, or `None` when it panicked. What the work held is
/// dropped by then; the caller goes on with state it can still trust.
///
/// This and [`caught`] are not `async` functions, because such a function's
/// future keeps its argument beside every place it is moved to. Work that is
/// caught at several levels would then take several times its size at each of
/// them, which overflowed a thread's stack. Here it moves to the heap at once.
pub(crate) fn catch<'a, T>(work: impl Future<Output = T> + Send + 'a) -> Caught<'a, T> {
    Caught(Box::pin(work))
}

/// [`catch`], with a panic logged as the `job` of `owner` it ended.
pub(crate) fn caught<'a, T: 'a>(
    job: &'a str,
    owner: &'a str,
    work: impl Future<Output = T> + Send + 'a,
) -> impl Future<Output = Option<T>> + Send + 'a {
    let work = catch(work);
    async move {
        let done = work.await;
        if done.is_none() {
            log(job, owner);
        }
        done
    }
}

/// The panic's own message stays out of the log: it can quote what the job
/// worked on.
pub(crate) fn log(job: &str, owner: &str) {
    tracing::error!(%job, %owner, "ck-mc: a job panicked; its owner's next job starts afresh");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Work with a large state stays one pointer in what waits for it, at
    /// every level it is caught at.
    #[test]
    fn caught_work_stays_out_of_its_callers_state() {
        let large = async {
            let state = [0_u8; 64 * 1024];
            tokio::task::yield_now().await;
            state[0]
        };
        assert!(size_of_val(&large) >= 64 * 1024);
        let once = caught("summary", "chat", large);
        let twice = caught("dreamer", "chat", once);
        assert!(size_of_val(&twice) < 256, "{}", size_of_val(&twice));
    }

    fn stumble() {
        panic!("quoted words");
    }

    #[tokio::test]
    async fn a_panic_ends_only_the_work_and_is_logged_without_its_message() {
        let (done, log) = crate::test_log::logged_async(async {
            assert_eq!(caught("fine", "chat", async { 1 }).await, Some(1));
            caught("summary", "chat", async {
                tokio::task::yield_now().await;
                stumble();
            })
            .await
        })
        .await;
        assert_eq!(done, None);
        assert_eq!(log.matches("a job panicked").count(), 1, "{log}");
        assert!(
            log.contains("ERROR") && log.contains("job=summary"),
            "{log}"
        );
        assert!(!log.contains("quoted words"), "{log}");
    }
}
