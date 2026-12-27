//! Read-only app projections. Workers send projections without waiting; a separate
//! thread owns their replica and its SQLite connections. App reads never enter a
//! session's job queue or borrow a worker's database connection.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cortexkit_role_compaction::{read::SessionRef, wire::Refusal};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::causes;
use crate::storage_name::{rows_through, storage_of, StorageName};

mod cache;
mod cache_why;
pub(crate) mod docs;
mod dreamer;
mod fit;
pub(crate) mod head;
pub(crate) mod idle;
mod inbox;
mod memories;
mod open;
pub(crate) mod operation_copy;
mod pages;
pub(crate) mod persistence;
pub(crate) mod project_removal;
mod projects;
pub(crate) mod row;
mod search;
pub(crate) mod sessions;
mod states;
pub(crate) mod summaries;
pub(crate) mod summarizer;
mod watch;
pub(crate) use watch::Change;
pub use watch::Subscription;

pub const ROLE: (&str, &str) = ("mc-app-read", "v1");
pub(crate) const FIT_METHOD: &str = fit::METHOD;
pub(crate) const REPLY_BUDGET: usize = 512 * 1024;
const APP_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);
/// A chat's worker that waited this long for the reader is worth a log line.
const LONG_ACTIVATION: std::time::Duration = std::time::Duration::from_millis(100);

pub(crate) fn reply_bytes(method: &str, value: Value) -> Result<Vec<u8>, Refusal> {
    let bytes = result_bytes(value);
    if bytes.len() > REPLY_BUDGET {
        return Err(refuse(
            "reply_too_large",
            &format!("App reply for {method} exceeds the frame budget."),
            causes::answer_too_large(),
        ));
    }
    Ok(bytes)
}

pub(crate) fn result_bytes(value: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"result":value})).expect("app reply JSON")
}

pub(crate) fn memory_packs(context: Option<&crate::memory_profile::MemoryContext>) -> Value {
    json!({"project":crate::memory_categories::app_pack_state(context)})
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    pub last_model: Option<String>,
    pub failures: u64,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_at_ms: Option<i64>,
    #[serde(default)]
    pub failures_since_success: u64,
    #[serde(with = "stamp_map")]
    pub stamps: BTreeMap<(String, String), u64>,
}

mod stamp_map {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        map: &BTreeMap<(String, String), u64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        map.iter().collect::<Vec<_>>().serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<(String, String), u64>, D::Error> {
        Ok(Vec::<((String, String), u64)>::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}

#[derive(PartialEq, Serialize, Deserialize)]
pub(crate) struct Header {
    pub base: u64,
    pub newest: u64,
    pub ready: bool,
    pub meta: Value,
    pub breakdown: Breakdown,
}

impl Header {
    /// This header as compact JSON: the bytes `serde_json::to_string` writes
    /// for it, with the breakdown's summary items copied from the JSON made
    /// with them instead of serialized again ([`Breakdown::write_json`]).
    pub(crate) fn json(&self) -> String {
        let mut out = format!(
            "{{\"base\":{},\"newest\":{},\"ready\":{},\"meta\":{},\"breakdown\":",
            self.base, self.newest, self.ready, self.meta
        );
        self.breakdown.write_json(&mut out);
        out.push('}');
        out
    }
}

/// The summary items that end a token breakdown's `items` list, one per
/// summary the history head renders, with their compact JSON.
#[derive(Debug, Default)]
pub(crate) struct BreakdownSummaries {
    items: Vec<Value>,
    /// `items` as serde_json writes them, separated by commas, without the
    /// list's brackets.
    json: String,
}

impl BreakdownSummaries {
    pub(crate) fn new(items: Vec<Value>) -> Self {
        let json = items
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(",");
        Self { items, json }
    }
}

/// A session's token breakdown, as `session_data.read` returns it in
/// `token_breakdown`. Every step changes some of its members, but its
/// summary items change only with the history head's baseline, and there is
/// one per summary. So they are kept apart, in one list that updates share:
/// otherwise copying and comparing the breakdown on each step would cost
/// more the more summaries a session has. It compares, reads and serializes
/// as the one JSON object it stands for ([`Breakdown::to_value`]).
///
/// The summary items kept apart are exactly the `"item":"summary"` items
/// that end the `items` list, so two breakdowns are equal exactly when the
/// objects they stand for are.
#[derive(Clone, Debug, Default)]
pub(crate) struct Breakdown {
    /// Every member, except that `items` stops before the summary items.
    value: Value,
    summaries: Arc<BreakdownSummaries>,
}

impl Breakdown {
    /// `value`'s `items` list must not end with a summary item: those are
    /// `summaries`, which need `value` to have an `items` list.
    pub(crate) fn new(value: Value, summaries: Arc<BreakdownSummaries>) -> Self {
        debug_assert!(summaries.items.is_empty() || value["items"].is_array());
        debug_assert!(value["items"]
            .as_array()
            .and_then(|items| items.last())
            .is_none_or(|last| last["item"] != "summary"));
        Self { value, summaries }
    }

    /// The breakdown that `value` is, with the summary items ending its
    /// `items` list kept apart.
    pub(crate) fn from_value(mut value: Value) -> Self {
        let summaries = match value.get_mut("items").and_then(Value::as_array_mut) {
            Some(items) => {
                let trailing = items
                    .iter()
                    .rev()
                    .take_while(|item| item["item"] == "summary")
                    .count();
                items.split_off(items.len() - trailing)
            }
            None => Vec::new(),
        };
        Self {
            value,
            summaries: Arc::new(BreakdownSummaries::new(summaries)),
        }
    }

    /// The whole breakdown as one JSON object.
    pub(crate) fn to_value(&self) -> Value {
        let mut value = self.value.clone();
        if let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) {
            items.extend(self.summaries.items.iter().cloned());
        }
        value
    }

    /// Every member but the summary items: `items` stops before them.
    pub(crate) fn without_summaries(&self) -> &Value {
        &self.value
    }

    /// Whether both hold the one summary list a single update made.
    #[cfg(test)]
    pub(crate) fn shares_summaries(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.summaries, &other.summaries)
    }

    /// Append the bytes serde_json writes for this breakdown to `out`,
    /// copying the summary items' JSON as it was made with them. JSON objects
    /// keep their members in key order, so this follows the same order.
    fn write_json(&self, out: &mut String) {
        let Some(members) = self
            .value
            .as_object()
            .filter(|_| !self.summaries.items.is_empty())
        else {
            out.push_str(&self.value.to_string());
            return;
        };
        out.push('{');
        for (index, (key, value)) in members.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(&Value::from(key.as_str()).to_string());
            out.push(':');
            if key == "items" {
                out.push('[');
                for item in value.as_array().map(Vec::as_slice).unwrap_or_default() {
                    out.push_str(&item.to_string());
                    out.push(',');
                }
                out.push_str(&self.summaries.json);
                out.push(']');
            } else {
                out.push_str(&value.to_string());
            }
        }
        out.push('}');
    }
}

impl PartialEq for Breakdown {
    fn eq(&self, other: &Self) -> bool {
        // Updates share one summary list until the baseline changes, so the
        // items are compared only when the lists differ.
        self.value == other.value
            && (Arc::ptr_eq(&self.summaries, &other.summaries)
                || self.summaries.items == other.summaries.items)
    }
}

/// A member other than `items`, whose summary items are kept apart: read
/// the whole list from [`Breakdown::to_value`].
impl std::ops::Index<&str> for Breakdown {
    type Output = Value;
    fn index(&self, key: &str) -> &Value {
        assert_ne!(key, "items", "a breakdown's items are read from to_value()");
        &self.value[key]
    }
}

impl Serialize for Breakdown {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        struct Items<'a>(&'a Value, &'a [Value]);
        impl Serialize for Items<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let leading = self.0.as_array().map(Vec::as_slice).unwrap_or_default();
                let mut list = serializer.serialize_seq(Some(leading.len() + self.1.len()))?;
                for item in leading.iter().chain(self.1) {
                    list.serialize_element(item)?;
                }
                list.end()
            }
        }
        let Some(members) = self
            .value
            .as_object()
            .filter(|_| !self.summaries.items.is_empty())
        else {
            return self.value.serialize(serializer);
        };
        let mut map = serializer.serialize_map(Some(members.len()))?;
        for (key, value) in members {
            if key == "items" {
                map.serialize_entry(key, &Items(value, &self.summaries.items))?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Breakdown {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self::from_value)
    }
}

pub(crate) struct Update {
    pub key: SessionRef,
    pub header: Arc<Header>,
    pub rows: Vec<(String, Arc<Message>)>,
    pub reset_from: Option<u64>,
    pub prune_before: Option<u64>,
    /// The session's summaries changed: the replica reads their index from
    /// `mc.db` again.
    pub summaries_changed: bool,
    pub decisions: Option<Arc<Vec<Value>>>,
    pub reverted: bool,
    /// The update holds the session's whole projection, not only what
    /// changed, because the replica asked for it ([`cache::Anew`]).
    pub whole: bool,
    pub head: head::ReadState,
}

#[derive(Clone)]
pub(crate) struct IndexRow {
    pub mid: String,
    pub ordinal: u64,
    pub at_ms: u64,
}

/// A transcript entry's app row, with its place and time. The session worker
/// builds it once and the replica shares it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Message {
    pub ordinal: u64,
    pub at_ms: u64,
    pub row: row::Row,
}

/// What the replica holds of one session.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Snapshot {
    pub key: SessionRef,
    pub base: u64,
    pub newest: u64,
    pub ready: bool,
    pub meta: Value,
    pub breakdown: Breakdown,
    /// The session's summaries by ids and ordinals, with their message
    /// times. Their bodies stay in `mc.db` ([`summaries`]).
    pub compartments: Vec<summaries::Summary>,
    /// Rows the session worker built, shared with it, by message id.
    pub messages: BTreeMap<String, Arc<Message>>,
    pub decisions: Vec<Value>,
}

/// A session's projection with every message row rendered as the JSON the
/// apps read, for tests to inspect.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Rendered {
    pub key: SessionRef,
    pub base: u64,
    pub newest: u64,
    pub ready: bool,
    pub meta: Value,
    pub breakdown: Breakdown,
    pub compartments: Vec<summaries::Summary>,
    pub messages: BTreeMap<String, RenderedMessage>,
    pub decisions: Vec<Value>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RenderedMessage {
    pub ordinal: u64,
    pub at_ms: u64,
    pub row: Value,
}

#[cfg(test)]
impl Snapshot {
    pub(crate) fn rendered(&self) -> Rendered {
        Rendered {
            key: self.key.clone(),
            base: self.base,
            newest: self.newest,
            ready: self.ready,
            meta: self.meta.clone(),
            breakdown: self.breakdown.clone(),
            compartments: self.compartments.clone(),
            messages: self
                .messages
                .iter()
                .map(|(mid, message)| {
                    (
                        mid.clone(),
                        RenderedMessage {
                            ordinal: message.ordinal,
                            at_ms: message.at_ms,
                            row: message.row.to_value(mid),
                        },
                    )
                })
                .collect(),
            decisions: self.decisions.clone(),
        }
    }
}

#[derive(Clone)]
pub struct AppRead {
    tx: mpsc::Sender<Command>,
    anew: cache::Anew,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForgetScope {
    Runner,
    /// An agent-data install replaced the shared rows under this name.
    SharedRows,
    /// This name is no longer served under any runner on this computer.
    MovedAway,
}

enum Command {
    #[cfg(test)]
    FitProbe(Option<u64>, oneshot::Sender<Arc<fit::Probe>>),
    #[cfg(test)]
    FitStats(oneshot::Sender<(usize, usize, usize, usize)>),
    #[cfg(test)]
    CacheStats(oneshot::Sender<(usize, usize)>),
    #[cfg(test)]
    LoadGate(mpsc::Sender<()>, mpsc::Receiver<()>),
    #[cfg(test)]
    ThreadGate(oneshot::Sender<()>, mpsc::Receiver<()>),
    #[cfg(test)]
    SummarizerReadAt(SessionRef, i64, oneshot::Sender<Result<Value, Refusal>>),
    #[cfg(test)]
    FreezeClock(Option<u64>, oneshot::Sender<()>),
    #[cfg(test)]
    ForgetStoreTry(oneshot::Sender<()>),
    ObserveExit(mpsc::Sender<()>),
    Activate(SessionRef, oneshot::Sender<()>),
    #[cfg(test)]
    Publish(Box<Snapshot>),
    Update(Update, Option<summarizer::Projection>),
    Summarizer(SessionRef, summarizer::Projection),
    SummarizerSaved(SessionRef),
    ColdSummarizerStopped(SessionRef, summarizer::Projection),
    ForgetSession(SessionRef, ForgetScope),
    /// The module installed the session's rows: see [`Replica::installed`].
    Installed(SessionRef),
    /// The session's worker saved its projection and stopped: see
    /// [`Replica::release`].
    Release(SessionRef),
    Read(String, Value, oneshot::Sender<Result<Value, Refusal>>),
    Fit(Value, fit::Reply),
    PackChangePreview(Value, oneshot::Sender<Result<Value, Refusal>>),
    RunnerHead(
        String,
        Value,
        cortexkit_role_compaction::view::AppliedViewAnswer,
        oneshot::Sender<Result<Value, Refusal>>,
    ),
    Watch(
        String,
        Value,
        oneshot::Sender<Result<Subscription, Refusal>>,
    ),
    /// A session set up in this process: its key, project id, project
    /// folder and preset.
    SessionSeen(SessionRef, String, String, String),
    /// Whether a session of the project has been set up with the module,
    /// as the project reads decide it.
    KnowsProject(String, oneshot::Sender<bool>),
    Changed(Change),
    PackProjection(SessionRef, Value),
    Attach(sessions::Attachment),
}

impl Command {
    /// Whether a caller waits for an answer from the stores.
    fn reads(&self) -> bool {
        self.is_read() || matches!(self, Self::KnowsProject(..))
    }
}

/// Where the module's writers tell the app reads what they changed, so open
/// pages reload on a notice instead of a timer.
#[derive(Clone)]
pub(crate) struct Notifier(mpsc::Sender<Command>);

impl Notifier {
    pub(crate) fn changed(&self, change: Change) {
        let _ = self.0.send(Command::Changed(change));
    }
}

/// Where a session's summaries name a message as their first or last one, so
/// a late transcript entry can fill those summaries' times without a scan
/// of every summary. Each entry is a summary's position times two, plus one
/// for its last message; entries are sorted by the message id they name,
/// which they find in the summary list they were made from.
#[derive(Default)]
struct BoundaryIndex(Vec<u32>);

impl BoundaryIndex {
    fn new(summaries: &[summaries::Summary]) -> Self {
        let mut entries: Vec<u32> = (0..summaries.len())
            .flat_map(|position| [position * 2, position * 2 + 1])
            .filter(|entry| Self::mid(summaries, *entry).is_some_and(|mid| !mid.is_empty()))
            .map(|entry| u32::try_from(entry).expect("summary count fits u32"))
            .collect();
        entries.sort_by(|a, b| {
            Self::mid(summaries, *a as usize)
                .cmp(&Self::mid(summaries, *b as usize))
                .then(a.cmp(b))
        });
        Self(entries)
    }

    /// The message `entry` names. `None` when `summaries` is shorter than the
    /// list the index was made from: such an entry then matches no message,
    /// and the thread that answers every app read goes on.
    fn mid(summaries: &[summaries::Summary], entry: usize) -> Option<&str> {
        let summary = summaries.get(entry / 2)?;
        Some(summary.boundaries()[entry % 2].0)
    }

    /// Each summary that names `mid` as its first (0) or last (1) message,
    /// by position in `summaries`, the list the index was made from.
    fn find<'a>(
        &'a self,
        summaries: &'a [summaries::Summary],
        mid: &'a str,
    ) -> impl Iterator<Item = (usize, usize)> + 'a {
        let start = self
            .0
            .partition_point(|entry| Self::mid(summaries, *entry as usize) < Some(mid));
        self.0[start..]
            .iter()
            .map(|entry| *entry as usize)
            .take_while(move |entry| Self::mid(summaries, *entry) == Some(mid))
            .map(|entry| (entry / 2, entry % 2))
    }
}

struct Replica {
    cache: cache::Cache,
    snapshots: HashMap<SessionRef, Snapshot>,
    boundaries: HashMap<SessionRef, BoundaryIndex>,
    /// Sessions whose summary index `mc.db` refused to give at the last
    /// try: their reads try again.
    summaries_unread: std::cell::RefCell<HashSet<SessionRef>>,
    known: HashSet<SessionRef>,
    load_failed: bool,
    store: Option<Connection>,
    context: Option<Connection>,
    sharing: Arc<crate::replica::sharing::Sharing>,
    packs: Arc<crate::memory_profile::Loader>,
    message_index: Option<Arc<crate::search::messages::IndexGeneration>>,
    message_coverage: std::cell::RefCell<crate::search::messages::Coverage>,
    watches: watch::Hub,
    summarizers: summarizer::Tracker,
    heads: HashMap<SessionRef, head::ReadState>,
    idle_heads: std::cell::RefCell<HashMap<SessionRef, idle::KeptHead>>,
    head_warnings: std::cell::RefCell<HashSet<(SessionRef, u64)>>,
    apps: sessions::Apps,
    stores: open::Stores,
}

impl AppRead {
    #[cfg(test)]
    pub(crate) fn new(store: Option<PathBuf>, context: Option<PathBuf>) -> Self {
        Self::with_message_index(store, context, None, Arc::default(), Arc::default())
    }

    pub(crate) fn with_message_index(
        store: Option<PathBuf>,
        context: Option<PathBuf>,
        message_index: Option<Arc<crate::search::messages::IndexGeneration>>,
        sharing: Arc<crate::replica::sharing::Sharing>,
        packs: Arc<crate::memory_profile::Loader>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let anew = cache::Anew::default();
        let asked = anew.clone();
        std::thread::Builder::new()
            .name("mc-app-read".into())
            .spawn(move || {
                // No caller waits on this thread's start, so it has no way to
                // report a failure.
                crate::thread_protection::protect_or_abort("app read");
                let fit_lane = fit::Lane::new(context.clone(), store.clone());
                let mut replica = Replica {
                    cache: cache::Cache {
                        anew: asked,
                        ..Default::default()
                    },
                    snapshots: HashMap::new(),
                    boundaries: HashMap::new(),
                    summaries_unread: Default::default(),
                    known: HashSet::new(),
                    load_failed: false,
                    store: None,
                    context: None,
                    sharing,
                    packs,
                    message_index,
                    message_coverage: Default::default(),
                    watches: watch::Hub::new(),
                    summarizers: Default::default(),
                    heads: HashMap::new(),
                    idle_heads: Default::default(),
                    head_warnings: Default::default(),
                    apps: Default::default(),
                    stores: open::Stores {
                        store,
                        context,
                        ..Default::default()
                    },
                };
                let mut exit_waiters = Vec::new();
                let mut inbox = inbox::Inbox::new(rx);
                replica.open_stores(std::time::Instant::now());
                loop {
                    replica.evict_idle(std::time::Instant::now());
                    let now = summarizer::status_now();
                    replica.summarizers.expire(now, &mut replica.watches);
                    let command = match inbox.next(replica.summarizers.sleep(now)) {
                        Ok(command) => command,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    replica
                        .summarizers
                        .expire(summarizer::status_now(), &mut replica.watches);
                    if command.caller_left() {
                        continue;
                    }
                    if command.reads() {
                        replica.open_stores(std::time::Instant::now());
                    }
                    match command {
                        #[cfg(test)]
                        Command::FitProbe(clock, reply) => {
                            let _ = reply.send(fit_lane.probe(clock));
                        }
                        #[cfg(test)]
                        Command::FitStats(reply) => {
                            let _ = reply.send(fit_lane.stats());
                        }
                        #[cfg(test)]
                        Command::CacheStats(reply) => {
                            let _ = reply.send((replica.cache.loads, replica.snapshots.len()));
                        }
                        #[cfg(test)]
                        Command::LoadGate(started, resume) => {
                            replica.cache.load_gate = Some((started, resume));
                        }
                        #[cfg(test)]
                        Command::ThreadGate(started, resume) => {
                            let _ = started.send(());
                            let _ = resume.recv();
                        }
                        #[cfg(test)]
                        Command::SummarizerReadAt(key, now, reply) => {
                            replica.summarizers.expire(now, &mut replica.watches);
                            let _ = reply.send(replica.read_summarizer(&key, &Map::new(), now));
                        }
                        #[cfg(test)]
                        Command::FreezeClock(at, reply) => {
                            FROZEN_NOW_MS.with(|frozen| frozen.set(at));
                            let _ = reply.send(());
                        }
                        #[cfg(test)]
                        Command::ForgetStoreTry(reply) => {
                            replica.stores.tried = None;
                            let _ = reply.send(());
                        }
                        Command::ObserveExit(waiter) => exit_waiters.push(waiter),
                        Command::Activate(key, reply) => {
                            replica.activate(&key);
                            replica.seed_summarizer(&key, true);
                            let _ = reply.send(());
                        }
                        #[cfg(test)]
                        Command::Publish(snapshot) => replica.publish(*snapshot),
                        Command::Update(update, summarizer) => {
                            replica.update_projection(update, summarizer)
                        }
                        Command::Summarizer(key, projection) => {
                            if replica.update_summarizer(&key, projection) {
                                replica.watches.changed(key);
                            }
                        }
                        Command::SummarizerSaved(key) => replica.summarizers.invalidate_saved(&key),
                        Command::ColdSummarizerStopped(key, projection) => {
                            replica.cold_summarizer_stopped(key, projection);
                        }
                        Command::ForgetSession(key, scope) => replica.forget_session(&key, scope),
                        Command::Installed(key) => replica.installed(key),
                        Command::Release(key) => replica.release(&key),
                        Command::Read(method, params, reply) => {
                            let _ = reply.send(replica.read(&method, &params));
                        }
                        Command::Fit(params, reply) => replica.fit(&params, &fit_lane, reply),
                        Command::PackChangePreview(params, reply) => {
                            let result = replica
                                .context
                                .as_ref()
                                .ok_or_else(pages::store_unavailable)
                                .and_then(|conn| {
                                    crate::memory_pack_service::preview::pack_change_preview(
                                        conn,
                                        &params,
                                        now_ms(),
                                    )
                                });
                            let _ = reply.send(result);
                        }
                        Command::RunnerHead(method, params, answer, reply) => {
                            let _ = reply.send(replica.runner_head(&method, &params, answer));
                        }
                        Command::Watch(caller, params, reply) => {
                            let result = replica.subscribe(caller, &params);
                            let _ = reply.send(result);
                        }
                        Command::SessionSeen(key, project, root, preset) => {
                            replica.session_seen(key, project, root, preset)
                        }
                        Command::KnowsProject(project, reply) => {
                            let _ = reply.send(replica.apps.knows(&project));
                        }
                        Command::Changed(change) => {
                            fit_lane.changed(&change);
                            replica.watches.publish(change);
                        }
                        Command::PackProjection(key, packs) => {
                            if let Some(snapshot) = replica.snapshots.get_mut(&key) {
                                let value = &mut snapshot.meta["memory_packs"];
                                if value != &packs {
                                    *value = packs;
                                    replica.watches.changed(key);
                                }
                            }
                        }
                        Command::Attach(attachment) => replica.apps.attached = Some(attachment),
                    }
                }
                drop(replica);
                drop(fit_lane);
                for waiter in exit_waiters {
                    let _ = waiter.send(());
                }
            })
            .expect("app read replica thread");
        Self { tx, anew }
    }

    #[cfg(test)]
    pub(crate) fn publish(&self, snapshot: Snapshot) {
        let _ = self.tx.send(Command::Publish(Box::new(snapshot)));
    }

    /// Whether the session's next update has to hold its whole projection.
    /// Asking answers for that update only.
    pub(crate) fn wants_whole(&self, key: &SessionRef) -> bool {
        self.anew.take(key)
    }

    /// Whether [`Self::wants_whole`] would answer yes, without answering for
    /// any update.
    pub(crate) fn asks_whole(&self, key: &SessionRef) -> bool {
        self.anew.asked(key)
    }

    /// Name who tells a session's worker that its whole projection is wanted.
    /// Called on the app-read thread, once for each time the session is asked
    /// for it. The module sets this once, when it is built.
    pub(crate) fn on_whole_wanted(&self, wake: Box<dyn Fn(&SessionRef) + Send + Sync>) {
        self.anew.wake_with(wake);
    }

    pub(crate) fn update_with_summarizer(
        &self,
        update: Update,
        projection: summarizer::Projection,
    ) {
        let _ = self.tx.send(Command::Update(update, Some(projection)));
    }

    pub(crate) fn pack_projection(&self, key: &SessionRef, packs: Value) {
        let _ = self.tx.send(Command::PackProjection(key.clone(), packs));
    }

    #[cfg(test)]
    pub(crate) fn update(&self, update: Update) {
        let _ = self.tx.send(Command::Update(update, None));
    }

    pub(crate) fn summarizer_changed(&self, key: &SessionRef, projection: summarizer::Projection) {
        let _ = self.tx.send(Command::Summarizer(key.clone(), projection));
    }

    pub(crate) fn summarizer_saved(&self, key: &SessionRef) {
        let _ = self.tx.send(Command::SummarizerSaved(key.clone()));
    }

    pub(crate) fn cold_summarizer_stopped(
        &self,
        key: &SessionRef,
        projection: summarizer::Projection,
    ) {
        let _ = self
            .tx
            .send(Command::ColdSummarizerStopped(key.clone(), projection));
    }

    #[cfg(test)]
    pub(crate) async fn summarizer_read_at(&self, key: &SessionRef, now: i64) -> Value {
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(Command::SummarizerReadAt(key.clone(), now, reply))
            .unwrap();
        answer.await.unwrap().unwrap()["row"]["summarizer"].clone()
    }

    /// Freeze (or, with `None`, free) the wall clock of this reader's
    /// thread, so a test can compare the complete replies of two reads.
    #[cfg(test)]
    pub(crate) async fn freeze_clock(&self, at: Option<u64>) {
        let (reply, done) = oneshot::channel();
        self.tx.send(Command::FreezeClock(at, reply)).unwrap();
        done.await.unwrap();
    }

    /// Let the next read try a closed store again at once.
    #[cfg(test)]
    async fn forget_store_try(&self) {
        let (reply, done) = oneshot::channel();
        self.tx.send(Command::ForgetStoreTry(reply)).unwrap();
        done.await.unwrap();
    }

    pub(crate) fn observe_exit(&self) -> mpsc::Receiver<()> {
        // Keep accepted waiters until the reader exits. Removing a waiter
        // earlier could let a fixture delete a store while it is still open.
        let (tx, rx) = mpsc::channel();
        let _ = self.tx.send(Command::ObserveExit(tx));
        rx
    }

    /// Pause the replica until the sender is signalled or dropped. The pause
    /// takes its turn among the reads ([`inbox`]).
    #[cfg(test)]
    pub(crate) async fn gate_thread(&self) -> mpsc::Sender<()> {
        let (started, waiting) = oneshot::channel();
        let (resume, held) = mpsc::channel();
        self.tx.send(Command::ThreadGate(started, held)).unwrap();
        waiting.await.unwrap();
        resume
    }

    pub(crate) async fn activate(&self, key: &SessionRef) {
        let (tx, rx) = oneshot::channel();
        let asked = std::time::Instant::now();
        if self.tx.send(Command::Activate(key.clone(), tx)).is_ok() {
            let _ = rx.await;
        }
        let waited = asked.elapsed();
        if waited >= LONG_ACTIVATION {
            tracing::info!(
                session = %key.session,
                waited_ms = %waited.as_millis(),
                "ck-mc: session: a job waited for the app reads before it started"
            );
        }
    }

    /// Drop everything this projection holds for a session a move took
    /// away or replaced, so no read is answered from the rows the move took
    /// or replaced. See [`Replica::forget_session`].
    pub(crate) fn forget_session(&self, key: &SessionRef, scope: ForgetScope) {
        let _ = self.tx.send(Command::ForgetSession(key.clone(), scope));
    }

    /// The module installed the session's rows (an agent-data move or
    /// restore, a legacy import, a harness switch's move): the session is
    /// known to the reads from now on, before its first Setup. See
    /// [`Replica::installed`].
    pub(crate) fn installed(&self, key: &SessionRef) {
        let _ = self.tx.send(Command::Installed(key.clone()));
    }

    /// The session's worker saved its projection and stopped: the snapshot
    /// is kept only while reads use it. See [`Replica::release`].
    pub(crate) fn release(&self, key: &SessionRef) {
        let _ = self.tx.send(Command::Release(key.clone()));
    }

    pub async fn read(&self, method: &str, params: Value) -> Result<Value, Refusal> {
        if method == fit::METHOD {
            let (reply, caller, mut pending) = fit::Reply::pair();
            self.tx
                .send(Command::Fit(params, reply))
                .map_err(|_| unavailable())?;
            return match tokio::time::timeout(APP_READ_DEADLINE, &mut pending).await {
                Ok(answer) => answer.map_err(|_| unavailable())?,
                Err(_) => {
                    caller.timed_out();
                    Err(fit::pending())
                }
            };
        }
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::Read(method.to_owned(), params, tx))
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())?
    }

    #[cfg(test)]
    pub(crate) async fn fit_probe(&self, clock: Option<u64>) -> Arc<fit::Probe> {
        let (reply, answer) = oneshot::channel();
        self.tx.send(Command::FitProbe(clock, reply)).unwrap();
        answer.await.unwrap()
    }

    #[cfg(test)]
    async fn fit_stats(&self) -> (usize, usize, usize, usize) {
        let (reply, answer) = oneshot::channel();
        self.tx.send(Command::FitStats(reply)).unwrap();
        answer.await.unwrap()
    }

    /// Use the same read-only context connection as app projections, without
    /// making the preview part of the app dispatch table.
    pub(crate) async fn pack_change_preview(&self, params: Value) -> Result<Value, Refusal> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::PackChangePreview(params, tx))
            .map_err(|_| pages::store_unavailable())?;
        rx.await.map_err(|_| pages::store_unavailable())?
    }

    async fn runner_head(
        &self,
        method: &str,
        params: Value,
        answer: cortexkit_role_compaction::view::AppliedViewAnswer,
    ) -> Result<Value, Refusal> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::RunnerHead(method.into(), params, answer, tx))
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())?
    }

    pub async fn watch(&self, caller: String, params: Value) -> Result<Subscription, Refusal> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Command::Watch(caller, params, tx))
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())?
    }

    /// A session set up with a project: the project is known to the app
    /// reads from now on, with its folder and the session's preset.
    pub(crate) fn session_seen(
        &self,
        key: &SessionRef,
        project: &crate::route::Project,
        preset: &str,
    ) {
        let _ = self.tx.send(Command::SessionSeen(
            key.clone(),
            project.id.clone(),
            project.root.clone(),
            preset.to_owned(),
        ));
    }

    pub(crate) fn notifier(&self) -> Notifier {
        Notifier(self.tx.clone())
    }

    /// Whether the project is one the app reads know: a session of it was
    /// set up with the module. The person's commands on a project use the
    /// same rule, so a project the reads answer `project_unknown` for is an
    /// unknown subject to them. For the reads and commands on memories and
    /// notes, a project that has any in the store is known too.
    pub(crate) async fn knows_project(&self, project: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .tx
            .send(Command::KnowsProject(project.to_owned(), tx))
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Hand the reads the module's settings and dreamer.
    pub(crate) fn attach(&self, attachment: sessions::Attachment) {
        let _ = self.tx.send(Command::Attach(attachment));
    }
}

impl Replica {
    fn forget_head(&mut self, key: &SessionRef) {
        self.heads.remove(key);
        self.idle_heads.borrow_mut().remove(key);
        self.head_warnings
            .borrow_mut()
            .retain(|(session, _)| session != key);
    }

    /// Drop the session's projection, its message boundaries, the heads
    /// captured for it, and the note that this process knows it. Any later
    /// read that passes the gate must not use that projection. Watchers are
    /// told it changed so they read it again.
    fn forget_session(&mut self, key: &SessionRef, scope: ForgetScope) {
        let matches = |other: &SessionRef| {
            if scope == ForgetScope::Runner {
                other == key
            } else {
                other.harness == key.harness && other.session == key.session
            }
        };
        let mut sessions: HashSet<SessionRef> = self
            .known
            .iter()
            .chain(self.snapshots.keys())
            .chain(self.cache.checkpoints.iter())
            .chain(self.cache.active.iter())
            .chain(self.boundaries.keys())
            .chain(self.heads.keys())
            .filter(|other| matches(other))
            .cloned()
            .collect();
        sessions.extend(
            self.idle_heads
                .borrow()
                .keys()
                .filter(|other| matches(other))
                .cloned(),
        );
        sessions.extend(
            self.head_warnings
                .borrow()
                .iter()
                .map(|(other, _)| other)
                .filter(|other| matches(other))
                .cloned(),
        );
        for session in sessions {
            self.forget_head(&session);
            self.boundaries.remove(&session);
            self.summaries_unread.borrow_mut().remove(&session);
            self.known.remove(&session);
            self.summarizers.remove(&session);
            let checkpoint = self.cache.checkpoints.remove(&session);
            self.cache.active.remove(&session);
            self.cache.used.remove(&session);
            self.cache.anew.take(&session);
            let had_snapshot = self.snapshots.remove(&session).is_some();
            if scope != ForgetScope::MovedAway && (had_snapshot || checkpoint) {
                self.watches.changed(session);
            }
        }
        if scope == ForgetScope::MovedAway {
            self.watches.chat_moved_away(&key.harness, &key.session);
        }
    }

    /// The module installed the session's rows in `mc.db` (and, for some
    /// installs, `sessions.db`), so it is known from now on, although no
    /// Setup has given it a projection yet. Until one does, its summaries
    /// are read from `mc.db` and the parts only a Setup makes answer as
    /// not ready ([`Replica::read`]). An agent-data install clears the
    /// session's `sessions.db` rows, so `sessions.db` alone would not name
    /// it; after a restart the module names it again from the move journal.
    fn installed(&mut self, key: SessionRef) {
        if self.known.insert(key.clone()) {
            // A watch may already name the session: its reads now answer.
            self.watches.changed(key);
        }
    }

    fn warn_head(&self, key: &SessionRef, result: &Value) {
        let version = result["as_of"]["view"].as_u64();
        let other = result["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message["sections"].as_array().is_some_and(|sections| {
                    sections.iter().any(|section| section["kind"] == "other")
                })
            })
        });
        if let Some(version) = version.filter(|_| other) {
            if self
                .head_warnings
                .borrow_mut()
                .insert((key.clone(), version))
            {
                tracing::warn!(
                    session = %key.session,
                    view_version = %version,
                    "ck-mc: session: context.head view has an unrecognized section; serving its remaining text unsplit"
                );
            }
        }
    }
    fn upgrade_breakdown(&self, snapshot: &mut Snapshot) {
        if snapshot
            .breakdown
            .without_summaries()
            .get("items")
            .is_none()
        {
            // Older snapshots retain block totals, but not summary tiers or
            // part identities. Upgrade only the attribution they can prove.
            // Without an `items` list a breakdown keeps no summary items
            // apart, so its value is the whole breakdown.
            let mut breakdown = snapshot.breakdown.to_value();
            let parts = breakdown["parts"].as_array().cloned().unwrap_or_default();
            breakdown["items"] = json!(["system_prompt", "tool_definitions", "memory", "project_docs", "user_profile"].into_iter().filter_map(|name| {
                let part = parts.iter().find(|part| part["part"] == name)?;
                Some(json!({"item":name,"tokens":part["tokens"],"source":if matches!(name, "system_prompt" | "tool_definitions") {
                    if part["tokens"].is_null() {"estimate"} else {"runner"}
                } else {"counted"}}))
            }).collect::<Vec<_>>());
            snapshot.breakdown = Breakdown::from_value(breakdown);
        }
    }

    #[cfg(test)]
    fn publish(&mut self, mut snapshot: Snapshot) {
        self.upgrade_breakdown(&mut snapshot);
        if let Some(previous) = self
            .snapshots
            .get(&snapshot.key)
            .filter(|_| self.store.is_none())
        {
            // In-memory fixtures have no durable message index. Keep prior
            // messages before the new base only if they are no later than
            // the newest message, excluding history removed by a revert.
            for (mid, message) in &previous.messages {
                if message.ordinal < snapshot.base && message.ordinal <= snapshot.newest {
                    snapshot
                        .messages
                        .entry(mid.clone())
                        .or_insert_with(|| Arc::clone(message));
                }
            }
        }
        // A test hands in a whole snapshot, whose summaries can differ from
        // the ones held before in more than their number.
        for summary in &mut snapshot.compartments {
            summary.at_ms = [None; 2];
        }
        self.enrich(&mut snapshot);
        if self.snapshots.get(&snapshot.key) == Some(&snapshot) {
            return;
        }
        let key = snapshot.key.clone();
        self.boundaries
            .insert(key.clone(), boundary_index(&snapshot));
        self.snapshots.insert(key.clone(), snapshot);
        self.watches.changed(key);
    }

    /// Read the session's summary index from `mc.db`, and find when
    /// each summary's first and last message were written
    /// ([`Replica::find_times`]). A summary the snapshot held already keeps
    /// the times it has, so one that was added is all that is looked up. If
    /// `mc.db` refuses the read, the summaries the snapshot held stay, and
    /// the session's next read tries again. With no `mc.db` (a fixture), the
    /// snapshot's own list is kept.
    fn enrich(&self, snapshot: &mut Snapshot) {
        if let Some(conn) = &self.context {
            match summaries::read_index(conn, &snapshot.key) {
                Ok(index) => {
                    let held = std::mem::replace(&mut snapshot.compartments, index);
                    summaries::keep_times(&held, &mut snapshot.compartments);
                    self.summaries_unread.borrow_mut().remove(&snapshot.key);
                }
                Err(error) => {
                    tracing::warn!(
                        session = %snapshot.key.session,
                        %error,
                        "ck-mc: session: reading summaries for the apps failed"
                    );
                    self.summaries_unread
                        .borrow_mut()
                        .insert(snapshot.key.clone());
                }
            }
        }
        self.find_times(
            &snapshot.key,
            &snapshot.messages,
            &mut snapshot.compartments,
        );
    }

    /// Find when the first and last message of each of `summaries` were
    /// written, where that is not known yet: from the rows the replica holds,
    /// then the saved message index, then the message search index. A long
    /// session has thousands of summaries, so each store is asked once for
    /// all of them.
    fn find_times(
        &self,
        key: &SessionRef,
        messages: &BTreeMap<String, Arc<Message>>,
        summaries: &mut [summaries::Summary],
    ) {
        summaries::fill_times(summaries, |mid, _| {
            messages.get(mid).map(|message| message.at_ms)
        });
        let unknown = summaries::without_time(summaries);
        if unknown.is_empty() {
            return;
        }
        if let Some(conn) = &self.store {
            let mids: Vec<&str> = unknown.iter().map(|(mid, _)| mid.as_str()).collect();
            let saved = crate::store::saved_message_times(conn, key, &mids).unwrap_or_default();
            summaries::fill_times(summaries, |mid, _| saved.get(mid).copied());
        }
        let unknown = summaries::without_time(summaries);
        if unknown.is_empty() {
            return;
        }
        if let Some((conn, name)) = self.stored(key) {
            let indexed = summaries::indexed_times(conn, &name, &unknown).unwrap_or_default();
            summaries::fill_times(summaries, |mid, ordinal| {
                indexed.get(&(mid.to_owned(), ordinal)).copied()
            });
        }
    }

    /// The connection to `mc.db` with the name the chat's message index is
    /// stored under there; `None` when it has none.
    fn stored(&self, key: &SessionRef) -> Option<(&Connection, StorageName)> {
        let conn = self.context.as_ref()?;
        let name = storage_of(conn, &key.harness, &key.session)
            .ok()
            .flatten()?;
        Some((conn, name))
    }

    /// What a known session with no saved projection holds for the reads
    /// of its summaries: their index, read from `mc.db` for this read only
    /// and not kept, so the session's first projection is loaded or built
    /// as before. It holds no message rows, view decisions or token counts,
    /// which only a Setup makes. The summaries' message times are left
    /// unread; the read that shows one summary reads that one's.
    fn stored_summaries(&self, key: &SessionRef) -> Result<Snapshot, Refusal> {
        let compartments = match &self.context {
            Some(conn) => summaries::read_index(conn, key).map_err(|_| {
                refuse(
                    "store_unavailable",
                    "The session's summaries could not be read.",
                    causes::chats_unreadable(),
                )
            })?,
            None => Vec::new(),
        };
        Ok(Snapshot {
            key: key.clone(),
            base: 0,
            newest: 0,
            ready: false,
            meta: Value::Null,
            breakdown: Breakdown::default(),
            compartments,
            messages: BTreeMap::new(),
            decisions: Vec::new(),
        })
    }

    /// Read the session's summary index again if `mc.db` refused it at
    /// the last try.
    fn retry_summaries(&mut self, key: &SessionRef) {
        if !self.summaries_unread.borrow().contains(key) {
            return;
        }
        if let Some(mut snapshot) = self.snapshots.remove(key) {
            self.enrich(&mut snapshot);
            self.boundaries
                .insert(key.clone(), boundary_index(&snapshot));
            self.snapshots.insert(key.clone(), snapshot);
        }
    }

    #[cfg(test)]
    fn update(&mut self, update: Update) {
        self.update_projection(update, None);
    }

    fn update_projection(&mut self, update: Update, summarizer: Option<summarizer::Projection>) {
        let status_changed =
            summarizer.is_some_and(|projection| self.update_summarizer(&update.key, projection));
        if update.whole {
            // Nothing of the saved rows is needed any more. A read may have
            // loaded them after the worker took the request for this update,
            // so the index made from their summaries goes with them.
            self.cache.anew.take(&update.key);
            self.snapshots.remove(&update.key);
            self.boundaries.remove(&update.key);
            self.cache
                .used
                .insert(update.key.clone(), std::time::Instant::now());
        }
        self.activate(&update.key);
        if self.ensure_loaded(&update.key).is_err() {
            if status_changed {
                self.watches.changed(update.key.clone());
            }
            self.cache.anew.ask(update.key);
            return;
        }
        self.apply_update(update, status_changed);
    }

    fn apply_update(&mut self, update: Update, status_changed: bool) {
        let _timing = crate::notice_cost_timing::span("app.replica");
        let key = update.key;
        self.cache.checkpoints.insert(key.clone());
        self.idle_heads.borrow_mut().remove(&key);
        self.heads.insert(key.clone(), update.head);
        let h = update.header;
        let mut snapshot = self.snapshots.remove(&key).unwrap_or_else(|| Snapshot {
            key: key.clone(),
            base: 0,
            newest: 0,
            ready: false,
            meta: Value::Null,
            breakdown: Breakdown::default(),
            compartments: Vec::new(),
            messages: BTreeMap::new(),
            decisions: Vec::new(),
        });
        let mut changed = status_changed
            || snapshot.base != h.base
            || snapshot.newest != h.newest
            || snapshot.ready != h.ready
            || snapshot.meta != h.meta
            || snapshot.breakdown != h.breakdown;
        snapshot.base = h.base;
        snapshot.newest = h.newest;
        snapshot.ready = h.ready;
        snapshot.meta = h.meta.clone();
        snapshot.breakdown = h.breakdown.clone();
        if let Some(from) = update.reset_from {
            let before = snapshot.messages.len();
            snapshot
                .messages
                .retain(|_, message| message.ordinal < from && message.ordinal <= h.newest);
            changed |= before != snapshot.messages.len();
        }
        if self.store.is_some() {
            if let Some(base) = update.prune_before {
                snapshot
                    .messages
                    .retain(|_, message| message.ordinal >= base);
            }
        }
        for (mid, row) in update.rows {
            if let Some(index) = self.boundaries.get(&key) {
                for (position, field) in
                    index.find(&snapshot.compartments, &mid).collect::<Vec<_>>()
                {
                    let time = &mut snapshot.compartments[position].at_ms[field];
                    changed |= *time != Some(row.at_ms);
                    *time = Some(row.at_ms);
                }
            }
            // The replica keeps the worker's own row, never a copy: an
            // equal row it held before is replaced too, so the two don't
            // both stay in memory.
            changed |= snapshot.messages.get(&mid) != Some(&row);
            snapshot.messages.insert(mid, row);
        }
        // A whole update starts from an empty list of summaries, whether or
        // not the worker saw them change.
        if update.summaries_changed || update.whole {
            self.enrich(&mut snapshot);
            self.boundaries
                .insert(key.clone(), boundary_index(&snapshot));
            changed = true;
        }
        if let Some(decisions) = update.decisions {
            snapshot.decisions = (*decisions).clone();
            changed = true;
        }
        self.snapshots.insert(key.clone(), snapshot);
        if changed {
            self.watches.changed(key);
        }
    }

    fn identity(&self, key: &SessionRef) -> Result<(), Refusal> {
        let mut candidates = self
            .known
            .iter()
            .chain(self.snapshots.keys())
            .chain(self.cache.checkpoints.iter())
            .filter(|s| s.harness == key.harness && s.session == key.session)
            .collect::<HashSet<_>>()
            .into_iter();
        let Some(actual) = candidates.next() else {
            if self.load_failed {
                return Err(refuse(
                    "store_unavailable",
                    "The session store could not be read.",
                    causes::chats_unreadable(),
                ));
            }
            return Err(refuse(
                "session_not_found",
                "No session matches the reference.",
                causes::chat_unknown(),
            ));
        };
        if candidates.next().is_some() {
            return Err(refuse(
                "session_ambiguous",
                "More than one conversation matches the session.",
                causes::chat_not_unique(),
            ));
        }
        if actual.runner != key.runner {
            return Err(Refusal::new(
                "session_runner_mismatch",
                "The session belongs to another runner.",
                Some(json!({"runner": actual.runner})),
            ));
        }
        Ok(())
    }

    fn locate(&self, key: &SessionRef) -> Result<&Snapshot, Refusal> {
        self.identity(key)?;
        // A crash may leave the write-ahead session record before its first
        // projection. The runner identity is still known; missing read state
        // is temporary, not a lasting session_not_found refusal.
        self.snapshots.get(key).ok_or_else(|| {
            let refusal = error(
                "store_unavailable",
                "The session read projection is not ready.",
            );
            if self.store.is_some() {
                causes::attach(refusal, causes::chat_ready_with_next_message())
            } else if self.load_failed {
                causes::attach(refusal, causes::chats_unreadable())
            } else {
                refusal
            }
        })
    }

    fn read_params<'a>(method: &str, params: &'a Value) -> Result<&'a Map<String, Value>, Refusal> {
        let allowed: &[&str] = match method {
            "session_data.read" => &["session", "section", "if_version"],
            "context.states" => &["session", "message_ids", "if_version"],
            "context.head" => &["session"],
            "context.head_section" => &[
                "session",
                "view",
                "slot",
                "section",
                "part",
                "offset",
                "max_bytes",
            ],
            "context.compartment" => &["session", "compartment_id"],
            "context.cache_why" => &["session", "views", "producers"],
            "context.search" => &["query", "scope", "sources", "cursor"],
            "memories.stats" => &["level", "owner"],
            fit::METHOD => fit::ALLOWED,
            "memories.page" => &[
                "level", "owner", "status", "category", "text", "cursor", "limit",
            ],
            "memories.get" | "dreamer.run" => &["id"],
            "observations.page" => &["cursor", "limit"],
            "projects.list" => &[],
            "facts.page" => &["project", "session", "cursor", "limit"],
            "dreamer.status" => &["project"],
            "dreamer.runs" => &["project", "task", "cursor", "limit"],
            "sessions.page" => &["project", "harness", "preset", "cursor", "limit"],
            "notes.page" => &["project", "session", "type", "status", "cursor", "limit"],
            _ => return Err(function_unknown()),
        };
        object(params, allowed)
    }

    fn read(&mut self, method: &str, params: &Value) -> Result<Value, Refusal> {
        let p = Self::read_params(method, params)?;
        if method == "context.search" {
            return self.search(p);
        }
        // Owner reads: memories, the dreamer, a project's sessions and notes.
        // None names a session to load.
        let owner_read = match method {
            "memories.stats" => Some(self.memories_stats(p)),
            "memories.page" => Some(self.memories_page(p)),
            "memories.get" => Some(self.memories_get(p)),
            "observations.page" => Some(self.observations_page(p)),
            "facts.page" => Some(self.facts_page(p)),
            "dreamer.status" => Some(self.dreamer_status(p)),
            "dreamer.runs" => Some(self.dreamer_runs(p)),
            "dreamer.run" => Some(self.dreamer_run(p)),
            "sessions.page" => Some(self.sessions_page(p)),
            "notes.page" => Some(self.notes_page(p)),
            "projects.list" => Some(self.projects_list()),
            _ => None,
        };
        if let Some(result) = owner_read {
            let mut fields = result?;
            envelope(method, &mut fields);
            return Ok(fields);
        }
        let key = session(p.get("session").unwrap_or(&Value::Null))?;
        if method == "context.head_section" {
            head::SectionRequest::parse(params)?;
        }
        self.identity(&key)?;
        if method == "session_data.read"
            && p.get("section").and_then(Value::as_str) == Some("summarizer")
        {
            return self.read_summarizer(&key, p, summarizer::status_now());
        }
        let loaded = self.ensure_loaded(&key);
        // Whether the store answered and holds no projection of the session:
        // no Setup has made one since it was installed or created.
        let unsaved = loaded.is_ok() && !self.snapshots.contains_key(&key);
        self.retry_summaries(&key);
        let stored;
        let mut stored_only = false;
        let snapshot = match loaded.and_then(|()| self.locate(&key)) {
            Err(refusal)
                if matches!(method, "context.head" | "context.head_section")
                    && refusal.code == "store_unavailable"
                    && self.known.contains(&key) =>
            {
                return self
                    .kept_head(&key, method, params)
                    .unwrap_or_else(|| Err(head::not_ready()))
            }
            // The session's summaries are in `mc.db` whether or not a Setup
            // has run, so the reads of them answer from there. Every other
            // part needs the projection a Setup makes, and stays refused as
            // not ready until then.
            Err(refusal)
                if matches!(method, "context.states" | "context.compartment")
                    && refusal.code == "store_unavailable"
                    && unsaved
                    && self.known.contains(&key) =>
            {
                stored = self.stored_summaries(&key)?;
                stored_only = true;
                &stored
            }
            // Nothing is on its way here, unlike in the other cases with this
            // code: a moved or imported chat gets its projection with its next
            // message. An app that doesn't read the reason treats both alike.
            Err(refusal)
                if refusal.code == "store_unavailable" && unsaved && self.known.contains(&key) =>
            {
                let waiting = Refusal::new(
                    "store_unavailable",
                    "The session is ready with its next message.",
                    Some(json!({"reason": "waits_for_next_message"})),
                );
                return Err(if self.store.is_some() {
                    causes::attach(waiting, causes::chat_ready_with_next_message())
                } else if self.load_failed {
                    causes::attach(waiting, causes::chats_unreadable())
                } else {
                    waiting
                });
            }
            result => result?,
        };
        if matches!(method, "context.head" | "context.head_section") {
            if let Some(state) = self.heads.get(&key).filter(|state| state.ready) {
                self.idle_heads.borrow_mut().remove(&key);
                return self.serve_head(
                    &key,
                    method,
                    params,
                    snapshot.breakdown.without_summaries(),
                    state,
                );
            }
            if let Some(result) = self.kept_head(&key, method, params) {
                return result;
            }
            return self.serve_head(
                &key,
                method,
                params,
                snapshot.breakdown.without_summaries(),
                self.heads.get(&key).unwrap_or(&head::ReadState::default()),
            );
        }
        let mut fields = match method {
            "session_data.read" => {
                let section = string(p, "section")?;
                let row_with_defaults;
                let breakdown;
                let row = match section {
                    "meta" => {
                        // An inactive session may still serve a checkpoint made
                        // before it recorded when its last failure happened.
                        match snapshot.meta.as_object() {
                            Some(row)
                                if !row.contains_key("historian_last_error_at_ms")
                                    || !row.contains_key("historian_failures_since_success") =>
                            {
                                let mut row = row.clone();
                                row.entry("historian_last_error_at_ms")
                                    .or_insert(Value::Null);
                                row.entry("historian_failures_since_success")
                                    .or_insert(json!(0));
                                row_with_defaults = Value::Object(row);
                                &row_with_defaults
                            }
                            _ => &snapshot.meta,
                        }
                    }
                    "token_breakdown" if snapshot.ready => {
                        breakdown = snapshot.breakdown.to_value();
                        &breakdown
                    }
                    "token_breakdown" => {
                        return Err(refuse(
                            "store_unavailable",
                            "The session transcript is not ready.",
                            causes::chat_not_started(),
                        ))
                    }
                    _ => return Err(function_unknown()),
                };
                let mut result = conditional(p, row)?;
                result["section"] = json!(section);
                if result["state"] == "ready" {
                    result["row"] = row.clone();
                }
                result
            }
            "context.states" => {
                let ids = strings(p.get("message_ids"), 100)?;
                // With no projection yet, every message the summaries don't
                // cover reads as not indexed, which is what the reads know.
                if !snapshot.ready && !stored_only {
                    return Err(refuse(
                        "store_unavailable",
                        "The session transcript is not ready.",
                        causes::chat_not_started(),
                    ));
                }
                let (ordinals, messages): (Vec<u64>, Vec<Value>) = ids.iter().map(|mid| {
                    let ordinal = if snapshot.messages.contains_key(mid) { None } else {
                        self.store.as_ref().and_then(|conn| conn.query_row("SELECT ordinal FROM app_read_message_index WHERE runner=?1 AND harness=?2 AND session=?3 AND message_id=?4",params![key.runner,key.harness,key.session,mid], |row| crate::store::read_unsigned(row, 0)).ok())
                            .or_else(|| self.stored(&key).and_then(|(conn, name)| conn.query_row("SELECT message_ordinal FROM message_history_source WHERE session_id=?1 AND harness=?2 AND message_id=?3 AND message_ordinal<=?4", params![name.id(),name.harness(),mid,rows_through(conn, &name).ok()?], |row| crate::store::read_unsigned(row, 0)).ok()))
                    };
                    states::message_state(snapshot, mid, ordinal)
                }).unzip();
                // A page lists only the summaries its requested messages touch.
                // A message can be covered by two of them after a switch to
                // another harness; its row names the oldest, the page lists both.
                let touched = |c: &summaries::Summary| {
                    let id = json!(c.id());
                    ordinals.iter().zip(&messages).any(|(&ordinal, message)| {
                        let named = &message["compartment_id"];
                        !named.is_null() && (*named == id || c.covers(ordinal))
                    })
                };
                let compartments: Vec<Value> = snapshot.compartments.iter().filter(|c| touched(c)).map(|c| json!({"compartment_id":c.id(), "ordinal":c.sequence, "first_message_id":c.first_message_id, "last_message_id":c.last_message_id})).collect();
                let body = json!({"messages":messages, "compartments":compartments});
                let mut result = conditional(p, &body)?;
                if result["state"] == "ready" {
                    result["messages"] = body["messages"].clone();
                    result["compartments"] = body["compartments"].clone();
                }

                result["moved_from_standalone"] = json!(false);
                result
            }
            "context.compartment" => {
                let id = string(p, "compartment_id")?;
                let missing = || error("compartment_not_found", "No compartment matches the id.");
                let not_found = || causes::attach(missing(), causes::summary_gone());
                let summary = snapshot
                    .compartments
                    .iter()
                    .find(|c| c.id() == id)
                    .ok_or_else(|| {
                        if self.context.is_none() || self.summaries_unread.borrow().contains(&key) {
                            causes::attach(missing(), causes::chats_unreadable())
                        } else {
                            not_found()
                        }
                    })?;
                // The body is read from `mc.db` for this read only.
                let body = self
                    .context
                    .as_ref()
                    .ok_or_else(|| causes::attach(missing(), causes::chats_unreadable()))
                    .and_then(|conn| {
                        summaries::read_body(conn, &key, summary.sequence).map_err(|_| {
                            refuse(
                                "store_unavailable",
                                "The session's summaries could not be read.",
                                causes::chats_unreadable(),
                            )
                        })
                    })?
                    .ok_or_else(not_found)?;
                let at_ms = if stored_only {
                    let mut alone = [summary.clone()];
                    self.find_times(&key, &snapshot.messages, &mut alone);
                    alone[0].at_ms
                } else {
                    summary.at_ms
                };
                let row = summaries::render(&body, at_ms);
                json!({"state":"ready", "version":version(&row), "compartment":row})
            }
            "context.cache_why" => {
                let views = p.get("views").filter(|views| !views.is_null());
                if let Some(views) = views {
                    // Exactly one form: a request naming both is refused.
                    if p.get("producers")
                        .is_some_and(|producers| !producers.is_null())
                    {
                        return Err(invalid("producers"));
                    }
                    cache_why::views(
                        self.store.as_ref(),
                        &key,
                        &snapshot.decisions,
                        views,
                        now_ms(),
                    )?
                } else {
                    // The `producers` form, answered exactly as before views
                    // were joined to decisions. The phone still sends it: it
                    // reads steps from the usage service (Astrocyte), and can
                    // ask by view only once that service returns each step's
                    // `view_version`. Remove this form once the apps have
                    // moved to the `views` form.
                    let producers = p
                        .get("producers")
                        .and_then(Value::as_array)
                        .filter(|v| !v.is_empty() && v.len() <= 100)
                        .ok_or_else(|| invalid("producers"))?;
                    for producer in producers {
                        let producer = object(producer, &["producer_ref", "at_ms"])?;
                        if string(producer, "producer_ref")?.len() > 512 {
                            return Err(invalid("producer_ref"));
                        }
                        if producer
                            .get("at_ms")
                            .is_some_and(|v| !v.is_null() && v.as_i64().is_none())
                        {
                            return Err(invalid("at_ms"));
                        }
                    }
                    // Compaction entries expose mid and generated_under, but not
                    // llm-runner's run_id/step_id/attempt_id. None can be derived
                    // from an ordinal or notice sequence, including after reverts.
                    json!({"join":"unavailable", "join_reason":"runner_step_identity_not_recorded", "producer_ref_kind":null, "managed":{"value":snapshot.breakdown.without_summaries()["managed"]["value"], "by":"ck_mc"}, "missing":[], "decisions":[], "next_cursor":null, "retention":{"max_rows":256, "oldest_retained_at_ms":snapshot.decisions.first().map(|v| &v["at_ms"])}})
                }
            }
            _ => unreachable!(),
        };
        envelope(method, &mut fields);
        Ok(fields)
    }
}

fn boundary_index(snapshot: &Snapshot) -> BoundaryIndex {
    // Late transcript entries can fill summary boundary dates. Index those
    // references once instead of rescanning every summary on each append.
    BoundaryIndex::new(&snapshot.compartments)
}

fn conditional(p: &Map<String, Value>, row: &Value) -> Result<Value, Refusal> {
    let version = version(row);
    let previous = p
        .get("if_version")
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("if_version"))
        })
        .transpose()?;
    Ok(
        json!({"state":if previous == Some(&version) {"unchanged"} else {"ready"}, "version":version}),
    )
}

pub(crate) fn version(value: &Value) -> String {
    format!(
        "mca1:{:x}",
        Sha256::digest(serde_json::to_vec(value).expect("JSON"))
    )
}

// A test's frozen wall clock for this thread's reads (the app read
// thread's, set through `AppRead::freeze_clock`), so two reads made one
// after the other carry the same `as_of_ms`.
#[cfg(test)]
thread_local! {
    static FROZEN_NOW_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Scope the existing test clock to synchronous work on the caller's thread.
#[cfg(test)]
pub(crate) fn with_frozen_now<T>(now: u64, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FROZEN_NOW_MS.with(|clock| clock.set(self.0));
        }
    }
    let _restore = Restore(FROZEN_NOW_MS.with(|clock| clock.replace(Some(now))));
    work()
}

pub(crate) fn now_ms() -> u64 {
    #[cfg(test)]
    if let Some(frozen) = FROZEN_NOW_MS.with(std::cell::Cell::get) {
        return frozen;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn envelope(method: &str, fields: &mut Value) {
    fields["schema"] = json!(1);
    fields["op"] = json!(method);
    fields["as_of_ms"] = json!(now_ms());
}
pub(crate) fn error(code: &str, message: &str) -> Refusal {
    Refusal::new(code, message, None)
}
pub(crate) fn refuse(code: &str, message: &str, cause: causes::Entry) -> Refusal {
    causes::attach(error(code, message), cause)
}
pub(crate) fn invalid(field: &str) -> Refusal {
    Refusal::new(
        "invalid_params",
        format!("Invalid {field}."),
        Some(json!({"field":field})),
    )
}
fn unavailable() -> Refusal {
    error("app_op_unavailable", "This app operation is not available.")
}
fn function_unknown() -> Refusal {
    causes::attach(unavailable(), causes::function_unknown())
}
pub(crate) fn object<'a>(
    value: &'a Value,
    allowed: &[&str],
) -> Result<&'a Map<String, Value>, Refusal> {
    let p = value.as_object().ok_or_else(|| invalid("params"))?;
    if p.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid("unknown_field"));
    }
    Ok(p)
}
pub(crate) fn string<'a>(p: &'a Map<String, Value>, key: &str) -> Result<&'a str, Refusal> {
    p.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.contains('\0'))
        .ok_or_else(|| invalid(key))
}
pub(crate) fn session(value: &Value) -> Result<SessionRef, Refusal> {
    let p = object(value, &["runner", "harness", "session"])?;
    Ok(SessionRef::new(
        string(p, "runner")?,
        string(p, "harness")?,
        string(p, "session")?,
    ))
}
pub(crate) fn strings(value: Option<&Value>, limit: usize) -> Result<Vec<String>, Refusal> {
    let values = value
        .and_then(Value::as_array)
        .filter(|v| !v.is_empty() && v.len() <= limit)
        .ok_or_else(|| invalid("list"))?;
    let mut result = Vec::new();
    for v in values {
        let s = v
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512 && !s.contains('\0'))
            .ok_or_else(|| invalid("list"))?;
        if result.iter().any(|v| v == s) {
            return Err(invalid("duplicate"));
        }
        result.push(s.to_owned());
    }
    Ok(result)
}

#[cfg(test)]
mod cause_samples_tests;
#[cfg(test)]
mod search_tests;
#[cfg(test)]
pub(crate) mod storage_name_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::update_v36_memory_samples;

#[cfg(all(test, target_os = "linux"))]
mod teardown_tests;

#[cfg(test)]
pub(crate) fn pin_retired_session_kind(result: &mut Value, frozen_sample: &std::path::Path) {
    assert!(
        result.get("session_kind").is_none(),
        "live app replies must omit session_kind: {result}"
    );
    // The older golden still documents a reply that included the member.
    let sample: Value = serde_json::from_slice(&std::fs::read(frozen_sample).unwrap()).unwrap();
    result["session_kind"] = sample["response"]["result"]
        .get("session_kind")
        .expect("the frozen app reply carried session_kind")
        .clone();
}

/// Takes the calls' own sizes (`call_tokens`) out of a live `context.states`
/// reply and gives it the version it has without them, so it can be checked
/// against samples tagged before that member. Asserts that exactly the tool
/// items carried one.
#[cfg(test)]
pub(crate) fn without_call_tokens(result: &mut Value) {
    let mut calls = 0;
    for message in result["messages"].as_array_mut().unwrap() {
        let items = message.get_mut("items").and_then(Value::as_array_mut);
        for item in items.into_iter().flatten() {
            let item = item.as_object_mut().unwrap();
            let own = item.remove("call_tokens").is_some();
            assert_eq!(own, item["kind"] == "tool", "{item:?}");
            calls += usize::from(own);
        }
    }
    assert!(calls > 0, "no call in {result}");
    let body = json!({"messages": result["messages"], "compartments": result["compartments"]});
    result["version"] = json!(version(&body));
}

/// Takes out of a live `sessions.page` or `dreamer.status` reply the members
/// the v27 samples added (each session row's `note_count`, each task's
/// `title` and `description`), so it can be checked against a sample set
/// tagged before them. Asserts each row carried its count, so a reply that
/// lost the member can't pass as an old one. Other replies are left alone.
#[cfg(test)]
pub(crate) fn without_v27_members(method: &str, result: &mut Value) {
    match method {
        "sessions.page" => {
            let rows = result.get_mut("sessions").and_then(Value::as_array_mut);
            for row in rows.into_iter().flatten() {
                let row = row.as_object_mut().unwrap();
                assert!(row.remove("note_count").is_some(), "{row:?}");
            }
        }
        "dreamer.status" => {
            let tasks = result.get_mut("tasks").and_then(Value::as_array_mut);
            for task in tasks.into_iter().flatten() {
                let task = task.as_object_mut().unwrap();
                task.remove("title");
                task.remove("description");
            }
        }
        _ => {}
    }
}

/// Keep comparing every field the samples before v36 had.
#[cfg(test)]
pub(crate) fn without_text_changed_at(method: &str, result: &mut Value) {
    let remove = |row: &mut Value| {
        assert!(row
            .as_object_mut()
            .unwrap()
            .remove("text_changed_at")
            .is_some());
    };
    match method {
        "memories.page" => result["memories"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .for_each(remove),
        "memories.get" => remove(&mut result["memory"]),
        _ => {}
    }
}

/// The older status samples predate the project-list member.
#[cfg(test)]
pub(crate) fn without_dreamer_included(method: &str, result: &mut Value) {
    if method == "dreamer.status" {
        result.as_object_mut().unwrap().remove("included");
    }
}

/// Project live replies onto the historical samples' fields without changing
/// their cursors, counts, or ordering.
#[cfg(test)]
pub(crate) fn without_fact_sessions_and_run_actions(method: &str, result: &mut Value) {
    match method {
        "facts.page" => {
            for row in result["facts"].as_array_mut().unwrap() {
                row.as_object_mut().unwrap().remove("session");
            }
        }
        "dreamer.run" => {
            assert!(result["run"]
                .as_object_mut()
                .unwrap()
                .remove("changed_memories")
                .is_some());
        }
        _ => {}
    }
}

#[cfg(test)]
mod lazy_tests;

#[cfg(test)]
pub(crate) mod fixture_tests;

#[cfg(test)]
mod memories_tests;

#[cfg(test)]
pub(crate) mod dreamer_tests;

#[cfg(test)]
mod projects_tests;

#[cfg(test)]
mod sessions_tests;

#[cfg(test)]
mod calls_samples_tests;
#[cfg(test)]
mod samples_v15_tests;
#[cfg(test)]
mod samples_v16_tests;
#[cfg(test)]
mod samples_v17_tests;
#[cfg(test)]
mod samples_v18_tests;
#[cfg(test)]
mod samples_v41_tests;

#[cfg(test)]
mod cache_why_tests;

#[cfg(test)]
mod compact_rows_tests;
#[cfg(test)]
mod row_tests;
#[cfg(test)]
mod shared_rows_tests;

#[cfg(test)]
mod pack_tests;

#[cfg(test)]
mod fit_tests;
#[cfg(all(test, feature = "managed-settings"))]
mod managed_read_tests;
