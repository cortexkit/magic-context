use std::time::{Duration, Instant};

const SLOW: Duration = Duration::from_millis(100);
const FAST: Duration = Duration::from_millis(25);

#[derive(Debug, Default)]
pub(super) struct Work {
    pub tables: Vec<String>,
    pub source_rows: usize,
    pub dependent_and_auxiliary_row_changes: u64,
}

impl Work {
    pub fn new(tables: Vec<String>, source_rows: usize, changes: u64) -> Self {
        Self {
            tables,
            source_rows,
            dependent_and_auxiliary_row_changes: changes.saturating_sub(source_rows as u64),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Transaction {
    pub elapsed: Duration,
    pub work: Work,
}

pub(super) fn measured<T>(
    clock: impl Fn() -> Instant,
    write: impl FnOnce() -> rusqlite::Result<(T, Work)>,
) -> rusqlite::Result<(T, Transaction)> {
    let started = clock();
    let (result, work) = write()?;
    Ok((
        result,
        Transaction {
            elapsed: clock().duration_since(started),
            work,
        },
    ))
}

pub(super) struct Pace {
    limit: usize,
    pub longest: Transaction,
    pub over_100_ms: usize,
    warned: bool,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            limit: super::pool::BATCH,
            longest: Transaction::default(),
            over_100_ms: 0,
            warned: false,
        }
    }
}

impl Pace {
    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn observe(&mut self, transaction: Transaction) {
        let elapsed = transaction.elapsed;
        if elapsed > SLOW {
            self.over_100_ms += 1;
            self.limit = (self.limit / 2).max(1);
            if transaction.work.source_rows == 1 && !self.warned {
                self.warned = true;
                tracing::warn!(tables = ?transaction.work.tables, elapsed_ms = elapsed.as_millis(),
                    "ck-mc: moving one source row exceeded the write budget");
            }
        } else if elapsed < FAST {
            self.limit = (self.limit * 2).min(super::pool::BATCH);
        }
        if self.longest.elapsed < elapsed {
            self.longest = transaction;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_slow_batches_shrink_to_one_and_fast_batches_regrow_to_the_cap() {
        let mut pace = Pace::default();
        let tick = std::cell::Cell::new(Instant::now());
        for (elapsed_ms, expected) in [
            (100, 100),
            (101, 50),
            (25, 50),
            (110, 25),
            (120, 12),
            (101, 6),
            (101, 3),
            (101, 1),
            (101, 1),
            (24, 2),
            (24, 4),
            (24, 8),
            (24, 16),
            (24, 32),
            (24, 64),
            (24, 100),
            (24, 100),
        ] {
            let (_, transaction) = measured(
                || tick.get(),
                || {
                    tick.set(tick.get() + Duration::from_millis(elapsed_ms));
                    Ok(((), Work::default()))
                },
            )
            .unwrap();
            pace.observe(transaction);
            assert_eq!(pace.limit(), expected);
        }
        assert_eq!(pace.over_100_ms, 7);
        assert_eq!(pace.longest.elapsed, Duration::from_millis(120));
    }
}
