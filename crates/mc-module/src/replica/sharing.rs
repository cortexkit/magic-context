//! The computer's last observed sharing state. Reading it never contacts the hub.

use rusqlite::Connection;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::context_db::ContextDb;

const NOT_SET_UP_KEY: &str = "replica_hub_not_set_up";
/// The module's last observation that sharing waits because Entorhinal's
/// fleet join history cannot be read, with the time it was first made. Only
/// the offline doctor reads it; admission always reads the history live.
const JOIN_HISTORY_UNREADABLE_KEY: &str = "replica_join_history_unreadable";
const OUTBOX_BACKLOG: &str = "('pending', 'sending', 'too_large', 'unaddressable')";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum State {
    On,
    Disabled,
    NotSetUp,
    Unreachable,
    Moving,
    #[cfg(feature = "memory-replica")]
    ChangingFormat,
    #[cfg(feature = "memory-replica")]
    AwaitingMailbox,
}

#[cfg(feature = "memory-replica")]
const CHANGING_FORMAT: &str =
    "The shared memories on your hub are moving to a new form. New changes follow in a moment.";
#[cfg(feature = "memory-replica")]
const AWAITING_MAILBOX: &str =
    "The hub doesn't have the new shared memory streams yet. Changes are waiting on this computer.";

impl Default for State {
    fn default() -> Self {
        if super::FEATURE {
            Self::Unreachable
        } else {
            Self::Disabled
        }
    }
}

impl State {
    pub(crate) fn headline(self, waiting: u64) -> String {
        let changes = if waiting == 1 { "change" } else { "changes" };
        match self {
            Self::On => "memory sharing is on".into(),
            Self::Disabled => "memory sharing is switched off".into(),
            Self::NotSetUp => {
                "memory sharing is off on this computer until `ck upgrade` sets up a hub".into()
            }
            Self::Unreachable => {
                format!("the hub is unreachable; {waiting} {changes} waiting to be shared")
            }
            Self::Moving => format!("the hub is moving; {waiting} {changes} waiting to be shared"),
            #[cfg(feature = "memory-replica")]
            Self::ChangingFormat => CHANGING_FORMAT.into(),
            #[cfg(feature = "memory-replica")]
            Self::AwaitingMailbox => AWAITING_MAILBOX.into(),
        }
    }

    pub(crate) fn app(self, waiting_changes: u64) -> Value {
        let (state, reason) = match self {
            Self::On => ("on", None),
            Self::Disabled => ("off", Some("disabled")),
            Self::NotSetUp => ("off", Some("not_set_up")),
            Self::Unreachable => ("waiting", Some("unreachable")),
            Self::Moving => ("waiting", Some("moving")),
            #[cfg(feature = "memory-replica")]
            Self::ChangingFormat => (
                if waiting_changes == 0 {
                    "on"
                } else {
                    "waiting"
                },
                Some(CHANGING_FORMAT),
            ),
            #[cfg(feature = "memory-replica")]
            Self::AwaitingMailbox => ("waiting", Some(AWAITING_MAILBOX)),
        };
        let mut value = json!({"state":state,"waiting_changes":waiting_changes});
        if let Some(reason) = reason {
            value["reason"] = json!(reason);
        }
        value
    }
}

pub(crate) struct Sharing(
    watch::Sender<State>,
    #[cfg(feature = "memory-replica")]
    std::sync::OnceLock<std::sync::Arc<crate::sharing_live::report::Health>>,
);

impl Default for Sharing {
    fn default() -> Self {
        Self(
            watch::channel(State::default()).0,
            #[cfg(feature = "memory-replica")]
            Default::default(),
        )
    }
}

impl Sharing {
    #[cfg(feature = "memory-replica")]
    pub(crate) fn attach_live(&self, health: std::sync::Arc<crate::sharing_live::report::Health>) {
        let _ = self.1.set(health);
    }

    #[cfg(feature = "memory-replica")]
    pub(crate) fn live_app(&self) -> Option<Value> {
        self.1.get().map(|health| health.snapshot().app())
    }

    pub(crate) fn get(&self) -> State {
        *self.0.borrow()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<State> {
        self.0.subscribe()
    }

    pub(crate) fn set(&self, state: State) {
        self.0.send_if_modified(|current| {
            if *current == state {
                return false;
            }
            *current = state;
            true
        });
    }
}

/// Only a refusal explicitly naming a missing hub is useful to the offline
/// doctor. Record it in the existing key/value table and clear it on the next
/// different observation. A fresh process has not observed anything yet.
#[derive(Default)]
pub(crate) struct Recorder(Option<bool>);

impl Recorder {
    pub(crate) fn observe(&mut self, db: &ContextDb, state: State) {
        let not_set_up = state == State::NotSetUp;
        if self.0 == Some(not_set_up) {
            return;
        }
        let result = db.with_connection(|conn| {
            if not_set_up {
                conn.execute(
                    "INSERT OR IGNORE INTO schema_migrations_meta(key, value) VALUES (?1, '1')",
                    [NOT_SET_UP_KEY],
                )
            } else {
                conn.execute(
                    "DELETE FROM schema_migrations_meta WHERE key = ?1",
                    [NOT_SET_UP_KEY],
                )
            }
        });
        if result.is_ok() {
            self.0 = Some(not_set_up);
        }
    }
}

pub(crate) fn last_observed_not_set_up(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = ?1 AND value = '1')",
        [NOT_SET_UP_KEY],
        |row| row.get(0),
    )
}

/// The health headline while the join gate holds sharing because the
/// history read gave no answer: an Entorhinal older than 0.1.105 has no such
/// read, and changes pile up until one answers.
pub(crate) fn join_history_unreadable_headline(waiting: u64) -> String {
    let changes = if waiting == 1 { "change" } else { "changes" };
    format!(
        "memory sharing is held because the fleet join history cannot be read; {waiting} {changes} waiting to be shared"
    )
}

/// Record whether sharing waits for an unreadable join history, keeping the
/// time it was first observed, for the offline doctor.
pub(crate) fn record_join_history_unreadable(
    conn: &Connection,
    unreadable: bool,
    now_ms: i64,
) -> rusqlite::Result<()> {
    if unreadable {
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations_meta(key, value) VALUES (?1, ?2)",
            rusqlite::params![JOIN_HISTORY_UNREADABLE_KEY, now_ms.to_string()],
        )?;
    } else {
        conn.execute(
            "DELETE FROM schema_migrations_meta WHERE key = ?1",
            [JOIN_HISTORY_UNREADABLE_KEY],
        )?;
    }
    Ok(())
}

/// Since when the module's last recorded observation says sharing waits for
/// an unreadable join history, if it does.
pub(crate) fn join_history_unreadable_since(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM schema_migrations_meta WHERE key = ?1",
        [JOIN_HISTORY_UNREADABLE_KEY],
        |row| row.get(0),
    )
    .optional()
}

/// `(waiting to share, local only)`, from one read transaction or the writer's
/// connection. The latter is held by the replica when it samples health.
pub(crate) fn backlog(conn: &Connection) -> rusqlite::Result<(u64, u64)> {
    use super::publish::{local_project_outbox, project_outbox_joins};
    let all: u64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM replica_outbox o {} WHERE o.state IN {OUTBOX_BACKLOG} AND NOT {}",
            project_outbox_joins(),
            local_project_outbox()
        ),
        [],
        |row| crate::store::read_unsigned(row, 0),
    )?;
    let local_only = super::local_only_outbox_count(conn, OUTBOX_BACKLOG)?;
    Ok((all - local_only, local_only))
}
