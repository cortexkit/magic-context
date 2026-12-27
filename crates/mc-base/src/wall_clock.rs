//! Wall-clock time for persisted timestamps.

// A test's frozen wall clock for this thread's reads (the app read
// thread's, set through `AppRead::freeze_clock`), so two reads made one
// after the other carry the same `as_of_ms`.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static FROZEN_NOW_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Scope the existing test clock to synchronous work on the caller's thread.
#[cfg(any(test, feature = "test-support"))]
pub fn with_frozen_now<T>(now: u64, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FROZEN_NOW_MS.with(|clock| clock.set(self.0));
        }
    }
    let _restore = Restore(FROZEN_NOW_MS.with(|clock| clock.replace(Some(now))));
    work()
}

pub fn app_read_ms() -> u64 {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(frozen) = FROZEN_NOW_MS.with(std::cell::Cell::get) {
        return frozen;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// The current time in milliseconds since the Unix epoch. A test can fix it
/// for its own thread ([`set_test_now`]).
pub fn now_ms() -> u64 {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(now) = TEST_NOW.with(std::cell::Cell::get) {
        return now;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_NOW: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Fix [`now_ms`] for the calling thread; `None` reads the system clock again.
#[cfg(any(test, feature = "test-support"))]
pub fn set_test_now(now: Option<u64>) {
    TEST_NOW.with(|cell| cell.set(now));
}
