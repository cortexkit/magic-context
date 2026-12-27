//! Every thread ck-mc starts protects itself first.
//!
//! On Windows, [`subc_os::protect_current_thread`] gives the calling thread a
//! protected access list, so other programs running as the same user can no
//! longer open it to suspend it, read or change its context, or rewrite its
//! access list. On macOS and Linux the call does nothing.
//!
//! A thread is exposed until it makes the call, so it is the first thing each
//! thread does:
//! - the main thread, at the top of `main`, before any runtime is built;
//! - every Tokio runtime's worker and blocking-pool threads, through
//!   [`runtime_thread_start`] registered with `on_thread_start`;
//! - every `std::thread` the module spawns, as the first statement of its
//!   closure.
//!
//! A failure means a broken environment, and ck-mc never runs a thread
//! unprotected: a thread that can report a failure for its job fails that
//! job, and any other thread ends the process ([`protect_or_abort`]).
//!
//! Only threads ck-mc starts itself are covered. Threads that libraries or
//! Windows create inside the process never make the call.
//! `thread_protection_tests.rs` holds the source scan that keeps every
//! runtime and thread in the module's code on this path.

use std::io;

/// Protect the calling thread (see [`subc_os::protect_current_thread`]).
/// Call it before the thread does any work.
pub fn protect_current_thread() -> io::Result<()> {
    #[cfg(any(test, feature = "test-support"))]
    CALLS.with(|calls| calls.set(calls.get() + 1));
    subc_os::protect_current_thread()
}

/// The stack of each thread of ck-mc's multi-thread runtimes; the default is
/// 2 MiB. A summary's work is a deep chain of futures, and a thread that
/// overflows its stack ends the whole process at once, with nothing in the
/// log. Only the pages that a thread has used take memory.
pub const RUNTIME_THREAD_STACK: usize = 8 * 1024 * 1024;

/// The hook every Tokio runtime ck-mc builds registers with
/// `on_thread_start`, so each worker and blocking-pool thread protects itself
/// before it runs a task. Tokio swallows a panic raised in this hook, so a
/// failure ends the process here instead.
pub fn runtime_thread_start() {
    protect_or_abort("Tokio runtime");
}

/// Protect the calling thread, or end the process when that fails. For a
/// thread with no way to report a failed job: running it unprotected is not
/// an option, and a panic would leave the rest of the module waiting on a
/// thread that is gone. The message goes to standard error, which is written
/// unbuffered and so survives the abort; the log writer may not flush first.
/// `thread` names the thread in that message.
pub fn protect_or_abort(thread: &str) {
    if let Err(error) = protect_current_thread() {
        eprintln!("ck-mc: could not protect a {thread} thread: {error}; stopping");
        std::process::abort();
    }
}

// How many times this thread called `protect_current_thread`: the tests check
// that each thread a runtime starts makes the call exactly once.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// How many times the calling thread has called [`protect_current_thread`].
#[cfg(any(test, feature = "test-support"))]
pub fn calls_on_this_thread() -> u32 {
    CALLS.with(std::cell::Cell::get)
}
