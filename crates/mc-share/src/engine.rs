use crate::{
    hub::{Hub, Mailbox, Published, Session, SessionId, StoredHead},
    store::{Store, Update},
    wire::{self, FileRef, Head, Seal},
    Version,
};

mod read;
mod write;

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;
const MAX_WAIT: u64 = 10 * 60 * 1000;
const RETAIN: usize = 3_000_000;
const CARRIED_LIMIT: usize = 8_000_000;
const BATCH: usize = 200;

/// A clock and entropy source provided by the caller so replication can be
/// driven without a wall clock, background threads or actual sleeps.
pub trait Runtime {
    /// Local time in milliseconds. It need not agree with peers' clocks.
    fn now_ms(&self) -> i64;

    /// Fresh entropy for random file, message, and lineage identities.
    fn random(&mut self) -> u128;
}

/// Result of one replication step. Waiting is scheduled externally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    /// A read, publication, or full-set operation consumed work.
    Progress,
    /// This computer has neither eligible work nor a full-set reason now.
    Idle,
    /// Recheck after the given local clock time before an elective compaction.
    WaitUntil(i64),
    /// An infrastructure response was unavailable or inconclusive.
    Retry,
    /// A key, stream space or health problem currently prevents writing.
    Blocked,
}

/// Local conditions that can delay or prevent a full-set write. The runtime
/// can display these without parsing log output or touching the hub.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Health {
    /// Higher private overlays that are not eligible to publish.
    pub private_rows: usize,
    /// Count of original mailbox envelopes still opaque locally.
    pub carried: usize,
    /// Bytes of those original envelopes, before the second seal.
    pub carried_bytes: usize,
    /// At least one envelope was first carried over a day ago.
    pub old_carried: bool,
    /// Carrying more would exceed the per-writer limit.
    pub carry_limit: bool,
    /// The current head has been inaccessible for a day or more.
    pub old_inaccessible_head: bool,
    /// A mailbox record failed validation with its key present.
    pub broken_message: bool,
    /// The full-set stream could not make space for the next file.
    pub full_file_stream: bool,
}

/// Compute the health counters from durable local observations.
pub fn health(store: &mut impl Store, now_ms: i64) -> Result<Health, crate::store::Unavailable> {
    let state = store.state()?;
    let opaque = store.carried()?;
    let mut health = Health {
        private_rows: store.private_count()?,
        old_inaccessible_head: state
            .inaccessible
            .is_some_and(|(_, since)| now_ms.saturating_sub(since) >= DAY),
        broken_message: state.broken_message,
        full_file_stream: state.file_full,
        ..Health::default()
    };
    for entry in opaque.iter().filter(|entry| !entry.opened) {
        health.carried += 1;
        health.carried_bytes += entry.message.bytes.len();
        health.old_carried |= now_ms.saturating_sub(entry.message.since) >= DAY;
    }
    health.carry_limit = health.carried_bytes > CARRIED_LIMIT;
    Ok(health)
}

#[derive(Clone)]
struct Current {
    stored: StoredHead,
    file: FileRef,
    head: Head,
    epoch: u64,
}

#[derive(Clone)]
struct View {
    current: Option<Current>,
    /// The observed CAS token even if the full-set head was unreadable.
    token: Option<StoredHead>,
    mailbox: Mailbox,
    gave_up: bool,
}

impl View {
    fn blocked(&self) -> bool {
        self.current.is_none() && self.token.is_some() && !self.gave_up
    }
}

struct Flight {
    id: String,
    bytes: Vec<u8>,
    number: Option<u64>,
    rows: Vec<Version>,
    carried: Option<String>,
}

/// Volatile scheduler for one replica. Dropping it at an await point cannot
/// lose store data: cursor and credit updates only happen in store transactions.
pub struct Engine {
    box_id: String,
    session: Option<SessionId>,
    view: Option<View>,
    checked_at: Option<i64>,
    check_at_idle: bool,
    write_after: Option<i64>,
    refused: bool,
    trimmed_on_refusal: Option<(u64, wire::Position)>,
    flight: Option<Flight>,
    restart_reader: bool,
}

impl Engine {
    /// Start with a required check. The store, not the engine, resumes any
    /// interrupted merge or recovery.
    pub fn new(box_id: String) -> Self {
        Self {
            box_id,
            session: None,
            view: None,
            checked_at: None,
            check_at_idle: false,
            write_after: None,
            refused: false,
            trimmed_on_refusal: None,
            flight: None,
            restart_reader: true,
        }
    }

    /// Ask for an immediate check, such as when a key arrives or a running
    /// reader is restarted by its transport.
    pub fn check_now(&mut self) {
        self.checked_at = None;
    }

    /// Check, read, send or advance a full-set write. The caller runs this
    /// again after progress, an external notification, or the next wake-up.
    pub async fn step(
        &mut self,
        hub: &mut impl Hub,
        store: &mut impl Store,
        seal: &impl Seal,
        rt: &mut impl Runtime,
    ) -> Activity {
        let session = if let Some(session) = self.session {
            session
        } else {
            let Ok(session) = hub.connect().await else {
                return Activity::Retry;
            };
            self.session = Some(session);
            self.check_now();
            session
        };
        match self.run(&mut hub.session(session), store, seal, rt).await {
            Ok(Activity::Progress) => {
                self.check_at_idle = true;
                Activity::Progress
            }
            Ok(activity) => activity,
            Err(error) => {
                if matches!(error, Interrupted::SessionOver) {
                    self.session = None;
                    self.view = None;
                    // Across a restore the same message number can refer to
                    // a different branch. Never reuse this branch's witness.
                    self.flight = None;
                    self.refused = false;
                    self.trimmed_on_refusal = None;
                    self.write_after = None;
                }
                self.restart_reader = true;
                self.check_now();
                Activity::Retry
            }
        }
    }

    async fn run(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &impl Seal,
        rt: &mut impl Runtime,
    ) -> Result<Activity, Interrupted> {
        let now = rt.now_ms();
        if self
            .checked_at
            .is_none_or(|last| now < last || now.saturating_sub(last) >= HOUR)
        {
            let checked = self.check(hub, store, seal, now, false).await?;
            if self.view.as_ref().is_some_and(|old| {
                old.token != checked.token || old.mailbox.first < checked.mailbox.first
            }) {
                self.refused = false;
                self.trimmed_on_refusal = None;
            }
            self.view = Some(checked);
            self.checked_at = Some(now);
            return Ok(Activity::Progress);
        }
        let view = self.view.clone().ok_or(Interrupted::Retry)?;
        if self.read_once(hub, store, seal, now).await? {
            return Ok(Activity::Progress);
        }
        let state = store.state()?;
        if self.flight.as_ref().is_some_and(|flight| {
            flight
                .number
                .is_some_and(|number| number <= state.position.number)
        }) {
            self.flight = None;
        }
        let pending = store.pending(wire::MESSAGE_ROWS)?;
        let carried = store.carried()?;
        let forward = carried
            .iter()
            .find(|message| !message.opened && message.source.is_none());
        if self
            .flight
            .as_ref()
            .is_some_and(|flight| match &flight.carried {
                Some(digest) => !carried.iter().any(|message| {
                    !message.opened
                        && message.source.is_none()
                        && message.message.digest() == *digest
                }),
                None => !flight.rows.iter().any(|row| pending.contains(row)),
            })
        {
            self.flight = None;
        }

        let covered = view.current.as_ref().map_or(0, |current| current.head.at);
        let mailbox = hub.mailbox(covered, RETAIN).await?;
        let newest = seal.newest_key();
        let urgent = self.refused || view.token.is_none();
        let recovering = state.recovery.is_some();
        let carry_reason = carried.iter().any(|message| message.opened && matches!(&message.source,
            Some(crate::store::Credit::File(file)) if view.current.as_ref().is_some_and(|current| &current.file.file == file)));
        let should_write = !view.blocked()
            && (urgent
                || recovering
                || state.damaged_file
                || mailbox.suffix_bytes > mailbox.capacity / 2
                || newest
                    .zip(mailbox.suffix_key)
                    .is_some_and(|(new, old)| new > old)
                || newest
                    .zip(view.current.as_ref())
                    .is_some_and(|(new, old)| new > old.epoch)
                || carry_reason);
        if !should_write {
            self.write_after = None;
        }

        if self.check_at_idle && !should_write {
            // Catch head changes when the reader drains its work instead of
            // leaving an otherwise idle replica waiting for the hourly check.
            self.check_at_idle = false;
            let checked = self.check(hub, store, seal, now, false).await?;
            self.checked_at = Some(now);
            let changed = checked.token != view.token
                || checked.mailbox.last != mailbox.last
                || checked.mailbox.first != view.mailbox.first
                || store.state()? != state;
            if changed {
                self.refused = false;
                self.trimmed_on_refusal = None;
            }
            self.view = Some(checked);
            if changed {
                return Ok(Activity::Progress);
            }
        }

        if should_write {
            let after = *self.write_after.get_or_insert_with(|| {
                now.saturating_add((rt.random() % (u128::from(MAX_WAIT) + 1)) as i64)
            });
            if urgent || now >= after {
                let checked = self.check(hub, store, seal, now, false).await?;
                self.checked_at = Some(now);
                self.view = Some(checked.clone());
                if checked.token != view.token || checked.mailbox.last != mailbox.last {
                    return Ok(Activity::Progress);
                }
                let result = self.write(hub, store, seal, rt, checked).await?;
                if result == Activity::Progress {
                    self.refused = false;
                    self.write_after = None;
                    self.flight = None;
                    self.check_now();
                }
                return Ok(result);
            }
        }

        if !self.refused && (!pending.is_empty() || forward.is_some()) {
            if self.flight.is_none() {
                self.flight = Some(if let Some(message) = forward {
                    Flight {
                        id: id(rt),
                        bytes: message.message.bytes.clone(),
                        number: None,
                        rows: Vec::new(),
                        carried: Some(message.message.digest()),
                    }
                } else if let Some(epoch) = newest {
                    make_flight(seal, epoch, id(rt), pending).await?
                } else {
                    return Ok(Activity::Blocked);
                });
            }
            if self
                .flight
                .as_ref()
                .is_some_and(|flight| flight.number.is_none())
            {
                let flight = self.flight.as_mut().expect("flight was prepared");
                match hub.publish(&self.box_id, &flight.id, &flight.bytes).await? {
                    Published::Accepted(number) => {
                        flight.number = Some(number);
                        self.trimmed_on_refusal = None;
                    }
                    Published::Full => {
                        self.refused = true;
                        self.check_now();
                        // Recheck the head before relying on its mailbox coverage.
                        let checked = self.check(hub, store, seal, now, true).await?;
                        let state = store.state()?;
                        let valid =
                            state.recovery.is_none() && !state.damaged_file && !checked.blocked();
                        if let Some(position) = checked
                            .current
                            .as_ref()
                            .filter(|_| valid)
                            .map(|current| current.head.position())
                        {
                            let trim = (checked.mailbox.created, position);
                            if self.trimmed_on_refusal.as_ref() != Some(&trim) {
                                hub.purge_mailbox(trim.1.number).await?;
                                // A second refusal after cleaning the covered prefix
                                // needs a new full set.
                                self.trimmed_on_refusal = Some(trim);
                                self.refused = false;
                            }
                        }
                        self.view = Some(checked);
                    }
                    Published::Conflict => return Err(Interrupted::Retry),
                }
                return Ok(Activity::Progress);
            }
        }

        if should_write {
            Ok(Activity::WaitUntil(
                self.write_after.expect("wait was calculated"),
            ))
        } else if view.blocked() || self.refused {
            Ok(Activity::Blocked)
        } else {
            Ok(Activity::Idle)
        }
    }
}

async fn make_flight(
    seal: &impl Seal,
    epoch: u64,
    id: String,
    mut rows: Vec<Version>,
) -> Result<Flight, Interrupted> {
    loop {
        match wire::encode_message(seal, epoch, &rows).await {
            Ok(bytes) => {
                return Ok(Flight {
                    id,
                    bytes,
                    number: None,
                    rows,
                    carried: None,
                })
            }
            Err(wire::Error::TooLarge) if rows.len() > 1 => rows.truncate(rows.len() / 2),
            Err(_) => return Err(Interrupted::Retry),
        }
    }
}

/// Evaluate the export policy when freezing or changing the placement of a
/// version. Both publishing paths subsequently use only the shared slots.
pub async fn may_leave(
    seal: &impl Seal,
    version: &Version,
    has_owner: bool,
    project_in_fleet: bool,
) -> Result<bool, wire::Error> {
    if !has_owner || !project_in_fleet {
        return Ok(false);
    }
    let epoch = seal.newest_key().ok_or(wire::Error::MissingKey)?;
    match wire::encode_message(seal, epoch, std::slice::from_ref(version)).await {
        Ok(_) => Ok(true),
        Err(wire::Error::TooLarge) => Ok(false),
        Err(error) => Err(error),
    }
}

fn id(rt: &mut impl Runtime) -> String {
    format!("{:032x}", rt.random())
}

#[derive(Clone, Copy, Debug)]
enum Interrupted {
    Retry,
    SessionOver,
}

impl From<crate::hub::Unavailable> for Interrupted {
    fn from(error: crate::hub::Unavailable) -> Self {
        match error {
            crate::hub::Unavailable::NoAnswer => Self::Retry,
            crate::hub::Unavailable::SessionOver => Self::SessionOver,
        }
    }
}

impl From<crate::store::Unavailable> for Interrupted {
    fn from(_: crate::store::Unavailable) -> Self {
        Self::Retry
    }
}
