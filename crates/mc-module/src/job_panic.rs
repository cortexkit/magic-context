//! Panics in work that runs on a task of its own. A panic ends only that
//! task, so whoever waits for the work to end has to learn that it did:
//! otherwise one failed job keeps a chat or a project busy until the module
//! restarts.

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::task::Poll;

/// The result of `work`, or `None` when it panicked. What the work held is
/// dropped by then; the caller goes on with state it can still trust.
pub(crate) async fn catch<T>(work: impl Future<Output = T>) -> Option<T> {
    let mut work = Box::pin(work);
    std::future::poll_fn(move |context| {
        match catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(context))) {
            Ok(polled) => polled.map(Some),
            Err(_) => Poll::Ready(None),
        }
    })
    .await
}

/// [`catch`], with a panic logged as the `job` of `owner` it ended.
pub(crate) async fn caught<T>(job: &str, owner: &str, work: impl Future<Output = T>) -> Option<T> {
    let done = catch(work).await;
    if done.is_none() {
        log(job, owner);
    }
    done
}

/// The panic's own message stays out of the log: it can quote what the job
/// worked on.
pub(crate) fn log(job: &str, owner: &str) {
    tracing::error!(%job, %owner, "ck-mc: a job panicked; its owner's next job starts afresh");
}

#[cfg(test)]
mod tests {
    use super::*;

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
