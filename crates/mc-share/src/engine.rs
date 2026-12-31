use crate::{
    hub::{Hub, Mailbox, Published, Session, SessionId, StoredHead},
    store::{Store, Update},
    wire::{self, FileRef, Head, Seal},
    Version,
};

mod age;
mod read;
mod write;

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;
const MAX_FILE_AGE: i64 = 7 * DAY;
const MAX_COVERED_MAIL_AGE: i64 = 13 * DAY;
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
    let opaque = store.carried_totals()?;
    Ok(Health {
        private_rows: store.private_count()?,
        carried: opaque.count,
        carried_bytes: opaque.bytes,
        old_carried: opaque
            .oldest
            .is_some_and(|since| now_ms.saturating_sub(since) >= DAY),
        carry_limit: opaque.bytes > CARRIED_LIMIT,
        old_inaccessible_head: state
            .inaccessible
            .is_some_and(|(_, since)| now_ms.saturating_sub(since) >= DAY),
        broken_message: state.broken_message,
        full_file_stream: state.file_full,
    })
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
}

/// Volatile scheduler for one replica. Dropping it at an await point cannot
/// lose store data: cursor and credit updates only happen in store transactions.
pub struct Engine {
    box_id: String,
    old_stream: Option<(u64, bool)>,
    session: Option<SessionId>,
    view: Option<View>,
    checked_at: Option<i64>,
    age_checked_at: Option<i64>,
    age_check_pending: bool,
    check_at_idle: bool,
    write_after: Option<i64>,
    refused: bool,
    trimmed_on_refusal: Option<(u64, wire::Position)>,
    flight: Option<Flight>,
    restart_reader: bool,
    merge_advanced: bool,
    failure_reason: Option<&'static str>,
}

impl Engine {
    /// Start with a required check. The store, not the engine, resumes any
    /// interrupted merge or recovery.
    pub fn new(box_id: String) -> Self {
        Self {
            box_id,
            old_stream: None,
            session: None,
            view: None,
            checked_at: None,
            age_checked_at: None,
            age_check_pending: false,
            check_at_idle: false,
            write_after: None,
            refused: false,
            trimmed_on_refusal: None,
            flight: None,
            restart_reader: true,
            merge_advanced: false,
            failure_reason: None,
        }
    }

    /// Add evidence from the local legacy import to the next normal full set.
    /// Evidence alone does not schedule a write.
    pub fn with_old_stream(mut self, last_seq: u64, complete: bool) -> Self {
        self.old_stream = Some((last_seq, complete));
        self
    }

    /// Ask for an immediate check, such as when a key arrives or a running
    /// reader is restarted by its transport.
    pub fn check_now(&mut self) {
        self.checked_at = None;
    }

    /// A retry reason that contains no row data, meaningful until the next step.
    pub fn failure_reason(&self) -> Option<&'static str> {
        self.failure_reason
    }

    /// Check, read, send or advance a full-set write. The caller runs this
    /// again after progress, an external notification, or the next wake-up.
    pub async fn step(
        &mut self,
        hub: &mut impl Hub,
        store: &mut impl Store,
        seal: &(impl Seal + Sync),
        rt: &mut impl Runtime,
    ) -> Activity {
        self.merge_advanced = false;
        self.failure_reason = None;
        let session = if let Some(session) = self.session {
            session
        } else {
            let session = match hub.connect().await {
                Ok(session) => session,
                Err(error) => {
                    self.failure_reason = Some(Interrupted::from(error).description());
                    return Activity::Retry;
                }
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
                self.failure_reason = Some(error.description());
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
                if self.merge_advanced {
                    self.check_at_idle = true;
                    Activity::Progress
                } else {
                    Activity::Retry
                }
            }
        }
    }

    async fn run(
        &mut self,
        hub: &mut impl Session,
        store: &mut impl Store,
        seal: &(impl Seal + Sync),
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
            if self
                .age_checked_at
                .is_none_or(|last| now < last || now.saturating_sub(last) >= HOUR)
            {
                self.age_checked_at = Some(now);
                self.age_check_pending = true;
            }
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
        let covered = view.current.as_ref().map_or(0, |current| current.head.at);
        let mailbox = hub.mailbox().await?;
        if state.recovery.is_none()
            && !state.damaged_file
            && self
                .expire_mail(hub, store, seal, now, &view, &mailbox)
                .await?
        {
            return Ok(Activity::Progress);
        }
        let log = store.mailbox_log(mailbox.first, covered, RETAIN)?;
        let newest = seal.newest_key();
        let urgent = self.refused || view.token.is_none();
        let recovering = state.recovery.is_some();
        let carry_reason = if let Some(current) = &view.current {
            store.file_has_opened(&current.file.file)?
        } else {
            false
        };
        let should_write = !view.blocked()
            && (urgent
                || recovering
                || state.damaged_file
                || log.suffix_bytes > mailbox.capacity / 2
                || view.current.as_ref().is_some_and(|current| {
                    current.aged(now) && mailbox.first <= mailbox.last && mailbox.last > covered
                })
                || newest
                    .zip(log.suffix_key)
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

        if !should_write
            && std::mem::take(&mut self.age_check_pending)
            && self
                .clear_aged(hub, store, seal, now, &view, &mailbox)
                .await?
        {
            return Ok(Activity::Progress);
        }

        if !self.refused {
            if self.flight.is_none() {
                self.flight = if let Some(message) = store.next_carried()? {
                    Some(Flight {
                        id: id(rt),
                        bytes: message.message.bytes,
                        number: None,
                    })
                } else if store.has_pending()? {
                    let Some(epoch) = newest else {
                        return Ok(Activity::Blocked);
                    };
                    match make_flight(seal, epoch, id(rt), store.pending(wire::MESSAGE_ROWS)?)
                        .await?
                    {
                        FlightAttempt::Ready(flight) => Some(flight),
                        FlightAttempt::Oversize { id, rank } => {
                            store.apply(Update::HoldOversize { id, rank })?;
                            return Ok(Activity::Progress);
                        }
                        FlightAttempt::Empty => None,
                    }
                } else {
                    None
                };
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

enum FlightAttempt {
    Ready(Flight),
    Oversize { id: String, rank: crate::Rank },
    Empty,
}

async fn make_flight(
    seal: &impl Seal,
    epoch: u64,
    id: String,
    mut rows: Vec<Version>,
) -> Result<FlightAttempt, Interrupted> {
    if rows.is_empty() {
        return Ok(FlightAttempt::Empty);
    }
    loop {
        match wire::encode_message(seal, epoch, &rows).await {
            Ok(bytes) => {
                return Ok(FlightAttempt::Ready(Flight {
                    id,
                    bytes,
                    number: None,
                }))
            }
            Err(wire::Error::TooLarge) if rows.len() > 1 => rows.truncate(rows.len() / 2),
            Err(wire::Error::TooLarge) => {
                return Ok(FlightAttempt::Oversize {
                    id: rows[0].id().to_owned(),
                    rank: rows[0].rank(),
                })
            }
            Err(_) => return Err(Interrupted::Retry),
        }
    }
}

/// Evaluate export eligibility without asking a vault to seal a message. The
/// bound includes the widest possible epoch and the contract's sealing growth.
pub fn may_leave(
    version: &Version,
    has_owner: bool,
    project_in_fleet: bool,
) -> Result<bool, wire::Error> {
    if !has_owner || !project_in_fleet {
        return Ok(false);
    }
    wire::singleton_fits(version)
}

fn id(rt: &mut impl Runtime) -> String {
    format!("{:032x}", rt.random())
}

#[derive(Clone, Copy, Debug)]
enum Interrupted {
    Retry,
    Reason(&'static str),
    SessionOver,
}

impl Interrupted {
    fn description(self) -> &'static str {
        match self {
            Self::Retry => "the shared-memory engine could not finish a step",
            Self::Reason(reason) => reason,
            Self::SessionOver => "the hub session ended before the operation finished",
        }
    }
}

impl From<crate::hub::Unavailable> for Interrupted {
    fn from(error: crate::hub::Unavailable) -> Self {
        match error {
            crate::hub::Unavailable::NoAnswer => {
                Self::Reason("the hub did not answer the shared-memory operation")
            }
            crate::hub::Unavailable::SessionOver => Self::SessionOver,
        }
    }
}

impl From<crate::store::Unavailable> for Interrupted {
    fn from(_: crate::store::Unavailable) -> Self {
        Self::Reason("the local shared-memory store did not finish the operation")
    }
}
