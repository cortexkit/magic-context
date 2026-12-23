//! Lets a test hold a search's reader on a chosen row, in the middle of an
//! SQL statement, and count the rows it reads. SQLite calls
//! [`HeldRows::row`] through a function a test registers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use rusqlite::functions::FunctionFlags;
use rusqlite::Connection;

/// Ends a hold nobody releases, so a regression fails instead of hanging.
const LONGEST_HOLD: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct HeldRows {
    read: AtomicU64,
    hold: Mutex<Option<Hold>>,
}

struct Hold {
    at: u64,
    reached: tokio::sync::oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl HeldRows {
    fn row(&self) {
        let row = self.read.fetch_add(1, Ordering::SeqCst) + 1;
        let held = self.hold.lock().unwrap().take_if(|hold| hold.at == row);
        if let Some(hold) = held {
            let _ = hold.reached.send(());
            let _ = hold.release.recv_timeout(LONGEST_HOLD);
        }
    }

    pub(crate) fn read(&self) -> u64 {
        self.read.load(Ordering::SeqCst)
    }

    /// Count from 0 again.
    pub(crate) fn reset(&self) {
        self.read.store(0, Ordering::SeqCst);
    }

    /// Count from 0 again and hold the reader on row `at`: the receiver
    /// says when it is held, a message on the sender lets it go on.
    pub(crate) fn hold_at(
        &self,
        at: u64,
    ) -> (tokio::sync::oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (reached, entered) = tokio::sync::oneshot::channel();
        let (go, release) = mpsc::channel();
        self.reset();
        *self.hold.lock().unwrap() = Some(Hold {
            at,
            reached,
            release,
        });
        (entered, go)
    }

    /// Count each row for which a statement on `conn` calls `count_row()`.
    pub(crate) fn count_calls(self: &Arc<Self>, conn: &Connection) {
        let rows = Arc::clone(self);
        conn.create_scalar_function("count_row", 0, FunctionFlags::SQLITE_UTF8, move |_| {
            rows.row();
            Ok(true)
        })
        .unwrap();
    }

    /// Count each memory whose visibility a statement on `conn` checks, and
    /// let every memory be visible.
    pub(crate) fn count_memories(self: &Arc<Self>, conn: &Connection) {
        let rows = Arc::clone(self);
        conn.create_scalar_function(
            "mc_memory_visible",
            3,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
            move |_| {
                rows.row();
                Ok(true)
            },
        )
        .unwrap();
    }
}

/// Wait until at most `holders` references to the store are left. A search
/// drops its own after its connection is back in the pool.
pub(crate) fn wait_for_readers(db: &Arc<crate::context_db::ContextDb>, holders: usize) {
    for _ in 0..120_000 {
        if Arc::strong_count(db) <= holders {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("a search did not end");
}
