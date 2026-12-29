//! Keep maintenance work off the runtime that serves sessions and leases.

use std::future::Future;
use std::time::Duration;

use tokio::runtime::{Builder, Handle, Runtime};
use tokio::task::{AbortHandle, JoinError};

/// Build the pool for the dreamer's timer and runs. Independent projects
/// can make progress concurrently without using the session workers.
pub fn build() -> std::io::Result<Runtime> {
    Builder::new_multi_thread()
        .thread_stack_size(crate::thread_protection::RUNTIME_THREAD_STACK)
        .on_thread_start(crate::thread_protection::runtime_thread_start)
        .worker_threads(2)
        .thread_name("ck-mc-dreamer")
        .enable_all()
        .build()
}

/// How long a stopping process waits for maintenance work that holds a thread.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Stop the pool when the process stops. Waiting tasks end at once. A step that
/// holds a thread, such as a read through a large store, can't be interrupted
/// and may take minutes. Dropping the runtime would wait for its end, however
/// long that is, and a restart of the module with it. The process exits right
/// after this: SQLite takes back a write that wasn't committed, and the next
/// start takes up unfinished runs.
pub fn stop(runtime: Runtime) {
    runtime.shutdown_timeout(STOP_WAIT);
}

/// Run an I/O operation on its owning runtime, even when maintenance
/// calls it. Unbound clients (such as test doubles) use the caller's runtime.
#[derive(Clone, Default)]
pub struct OnRuntime(Option<Handle>);

impl OnRuntime {
    pub fn current() -> Self {
        Self(Some(Handle::current()))
    }

    pub fn try_current() -> Self {
        Self(Handle::try_current().ok())
    }

    pub async fn run<F>(&self, operation: F) -> Result<F::Output, JoinError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if let Some(runtime) = self.0.as_ref().filter(|runtime| {
            Handle::try_current().map_or(true, |current| current.id() != runtime.id())
        }) {
            let task = runtime.spawn(operation);
            // Dropping the caller (e.g. on timeout) must still cancel its I/O.
            let _abort = AbortOnDrop(task.abort_handle());
            task.await
        } else {
            Ok(operation.await)
        }
    }
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    /// Far longer than the stop may wait, so a slow computer doesn't fail this.
    const PATIENCE: Duration = Duration::from_secs(60);

    /// Start work that ends only when the test says so, stop the pool
    /// meanwhile, and expect the stop to return first.
    fn stops_during(start: impl FnOnce(&super::Runtime, Box<dyn FnOnce() + Send>)) {
        let runtime = super::build().unwrap();
        let (started, has_started) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        start(
            &runtime,
            Box::new(move || {
                started.send(()).unwrap();
                let _ = released.recv();
            }),
        );
        has_started.recv_timeout(PATIENCE).unwrap();
        let (stopped, has_stopped) = mpsc::channel();
        let stopping = std::thread::spawn(move || {
            super::stop(runtime);
            let _ = stopped.send(());
        });
        let in_time = has_stopped.recv_timeout(PATIENCE);
        release.send(()).unwrap();
        stopping.join().unwrap();
        in_time.expect("the stop waited for work that was still running");
    }

    #[test]
    fn a_stop_does_not_wait_for_a_blocking_step() {
        stops_during(|runtime, work| {
            runtime.spawn_blocking(work);
        });
    }

    #[test]
    fn a_stop_does_not_wait_for_a_task_that_holds_its_thread() {
        stops_during(|runtime, work| {
            runtime.spawn(async move { work() });
        });
    }
}
