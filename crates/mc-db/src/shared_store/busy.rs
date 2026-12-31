use std::{
    cell::Cell,
    time::{Duration, Instant, SystemTime},
};

use mc_share::store::Unavailable;
use rusqlite::{Error, ErrorCode};

use super::unavailable;

type Pause = dyn Fn(Duration) -> Result<(), Unavailable> + Send;

#[derive(Default)]
pub(super) struct Wait {
    pub(super) pause: Option<Box<Pause>>,
    jitter: Cell<u32>,
    read_reported: Cell<bool>,
    write_reported: Cell<bool>,
    #[cfg(test)]
    pub(super) elapsed: Option<Box<dyn Fn() -> Duration + Send>>,
}

impl Wait {
    pub(super) fn read<T>(
        &self,
        attempt: impl FnMut() -> Result<rusqlite::Result<T>, Unavailable>,
    ) -> Result<T, Unavailable> {
        self.run(&self.read_reported, attempt)
    }

    pub(super) fn write<T>(
        &self,
        attempt: impl FnMut() -> Result<rusqlite::Result<T>, Unavailable>,
    ) -> Result<T, Unavailable> {
        self.run(&self.write_reported, attempt)
    }

    /// Retry attempts that are safe to replay. The attempt must release all
    /// database borrows before returning a busy error.
    fn run<T>(
        &self,
        reported: &Cell<bool>,
        mut attempt: impl FnMut() -> Result<rusqlite::Result<T>, Unavailable>,
    ) -> Result<T, Unavailable> {
        let limit = Duration::from_secs(5);
        let mut started = None::<Instant>;
        let mut delay = 5;
        loop {
            match attempt()? {
                Ok(value) => {
                    reported.set(false);
                    return Ok(value);
                }
                Err(error) if is_busy(&error) => {
                    let elapsed = started.get_or_insert_with(Instant::now).elapsed();
                    #[cfg(test)]
                    let elapsed = self.elapsed.as_ref().map_or(elapsed, |now| now());
                    let remaining = limit.saturating_sub(elapsed);
                    if remaining.is_zero() {
                        if !reported.replace(true) {
                            tracing::warn!("ck-mc: shared memories: the database stayed busy while sharing waited for its lock");
                        }
                        return Err(Unavailable);
                    }
                    let seed = if self.jitter.get() == 0 {
                        SystemTime::UNIX_EPOCH
                            .elapsed()
                            .unwrap_or_default()
                            .subsec_nanos()
                    } else {
                        self.jitter.get()
                    }
                    .wrapping_mul(1_664_525)
                    .wrapping_add(1_013_904_223);
                    self.jitter.set(seed);
                    let wait = Duration::from_millis(delay + u64::from(seed % 5)).min(remaining);
                    if let Some(pause) = &self.pause {
                        pause(wait)?;
                    } else {
                        std::thread::sleep(wait);
                    }
                    delay = (delay * 2).min(46);
                }
                Err(error) => return Err(unavailable(error)),
            }
        }
    }
}

fn is_busy(error: &Error) -> bool {
    error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
}
