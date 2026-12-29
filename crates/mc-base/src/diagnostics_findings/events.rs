use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use cortexkit_role_compaction::{read::SessionRef, view::ViewRefusal};

use super::*;

const MAX_EVENTS: usize = 2_000;
const VIEW_HINT: &str = "Look for ‘runner refused a view’ or ‘render_failed’ in the Magic Context log for a sampled chat and view version.";
const INDEX_HINT: &str = "Look for ‘updating the background search index failed’ in the Magic Context log for a sampled chat.";

pub struct Events {
    views: Mutex<Views>,
    index: Mutex<Ring<Subject>>,
    #[cfg(any(test, feature = "test-support"))]
    pub test_now: Option<i64>,
}

impl Default for Events {
    fn default() -> Self {
        Self::new(now_ms())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Subject {
    runner: String,
    harness: String,
    chat: String,
}

impl From<&SessionRef> for Subject {
    fn from(chat: &SessionRef) -> Self {
        Self {
            runner: bounded_id(&chat.runner),
            harness: bounded_id(&chat.harness),
            chat: bounded_id(&chat.session),
        }
    }
}

struct Entry<T> {
    at: i64,
    code: &'static str,
    evidence: T,
}

type Snapshot<T> = (Coverage, Vec<Arc<Entry<T>>>);

struct Ring<T> {
    started: i64,
    evicted: bool,
    entries: VecDeque<Arc<Entry<T>>>,
}

impl<T> Ring<T> {
    fn new(started: i64) -> Self {
        Self {
            started,
            evicted: false,
            entries: VecDeque::new(),
        }
    }

    fn push(&mut self, entry: Entry<T>, mut evict: impl FnMut(&T)) {
        let cutoff = entry.at.saturating_sub(MAX_WINDOW_MS);
        while self.entries.len() >= MAX_EVENTS
            || self.entries.front().is_some_and(|entry| entry.at < cutoff)
        {
            let old = self.entries.pop_front().expect("full or expired ring");
            self.evicted = true;
            evict(&old.evidence);
        }
        self.entries.push_back(Arc::new(entry));
    }

    fn snapshot(&self, now: i64, window: i64) -> Snapshot<T> {
        let cutoff = now.saturating_sub(MAX_WINDOW_MS);
        let expired = self.entries.iter().any(|entry| entry.at < cutoff);
        let truncated = self.evicted || expired;
        let since_ms = if truncated {
            self.entries
                .iter()
                .map(|entry| entry.at)
                .filter(|at| *at >= cutoff)
                .min()
                .unwrap_or(cutoff)
        } else {
            self.started
        };
        let since = now.saturating_sub(window);
        let events = self
            .entries
            .iter()
            .filter(|entry| (since..=now).contains(&entry.at))
            .cloned()
            .collect();
        (
            Coverage {
                since_ms,
                truncated,
                chats_omitted: None,
            },
            events,
        )
    }
}

struct View {
    chat: Subject,
    version: u64,
    recovered: Arc<AtomicBool>,
}

struct Views {
    ring: Ring<View>,
    // Shares one recovery flag across a chat's current refusals. An acceptance
    // ends the streak without removing those refusals from the window's count.
    ongoing: HashMap<Subject, (Arc<AtomicBool>, usize)>,
}

impl Events {
    pub fn new(started: i64) -> Self {
        Self {
            views: Mutex::new(Views {
                ring: Ring::new(started),
                ongoing: HashMap::new(),
            }),
            index: Mutex::new(Ring::new(started)),
            #[cfg(any(test, feature = "test-support"))]
            test_now: None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn at_test_time(now: i64) -> Self {
        Self {
            test_now: Some(now),
            ..Self::new(now)
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_findings(&self) -> Value {
        let mut reply = Reply::new(
            self.test_now.expect("fixed diagnostics clock"),
            DEFAULT_WINDOW_MS,
        );
        collect(Some(self), &mut reply);
        serde_json::from_slice::<Value>(&reply.into_bytes()).unwrap()["result"]["findings"].clone()
    }

    fn observed_at(&self) -> i64 {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(now) = self.test_now {
            return now;
        }
        now_ms()
    }

    pub fn view_refused(&self, chat: &SessionRef, version: u64, refusal: &ViewRefusal) {
        self.record_refusal(self.observed_at(), chat, version, refusal);
    }

    pub fn record_refusal(&self, at: i64, chat: &SessionRef, version: u64, refusal: &ViewRefusal) {
        let Ok(mut views) = self.views.lock() else {
            return;
        };
        let Views { ring, ongoing } = &mut *views;
        let chat = Subject::from(chat);
        let (recovered, count) = ongoing.entry(chat.clone()).or_default();
        *count += 1;
        ring.push(
            Entry {
                at,
                code: refusal_code(refusal),
                evidence: View {
                    chat,
                    version,
                    recovered: recovered.clone(),
                },
            },
            |old| {
                if let std::collections::hash_map::Entry::Occupied(mut active) =
                    ongoing.entry(old.chat.clone())
                {
                    let (recovered, count) = active.get_mut();
                    if Arc::ptr_eq(recovered, &old.recovered) {
                        *count -= 1;
                        if *count == 0 {
                            active.remove();
                        }
                    }
                }
            },
        );
    }

    pub fn view_accepted(&self, chat: &SessionRef) {
        self.recover(chat, None);
    }

    pub fn view_applied(&self, chat: &SessionRef, version: u64) {
        self.recover(chat, Some(version));
    }

    fn recover(&self, chat: &SessionRef, applied: Option<u64>) {
        let Ok(mut views) = self.views.lock() else {
            return;
        };
        if views.ongoing.is_empty() {
            return;
        }
        let chat = Subject::from(chat);
        let Some((recovered, _)) = views.ongoing.get(&chat) else {
            return;
        };
        // A report of an applied view can arrive after a refusal of a newer
        // one. It is not proof that the runner recovered from that refusal.
        if applied.is_some_and(|version| {
            views.ring.entries.iter().any(|entry| {
                entry.evidence.version >= version
                    && Arc::ptr_eq(&entry.evidence.recovered, recovered)
            })
        }) {
            return;
        }
        recovered.store(true, Ordering::Relaxed);
        views.ongoing.remove(&chat);
    }

    pub fn index_write_failed(&self, chat: &SessionRef, code: &'static str) {
        self.record_index_failure(self.observed_at(), chat, code);
    }

    pub fn record_index_failure(&self, at: i64, chat: &SessionRef, code: &'static str) {
        if let Ok(mut ring) = self.index.lock() {
            ring.push(
                Entry {
                    at,
                    code,
                    evidence: chat.into(),
                },
                |_| {},
            );
        }
    }
}

fn refusal_code(refusal: &ViewRefusal) -> &'static str {
    // In particular, BadField and RenderFailed carry runner-supplied text.
    // No variant payload is evidence; only the fixed wire code is retained.
    match refusal {
        ViewRefusal::BadChecksum => "bad_checksum",
        ViewRefusal::BadSince => "bad_since",
        ViewRefusal::BadField { .. } => "bad_field",
        ViewRefusal::Conflict { .. } => "conflict",
        ViewRefusal::CutBeforeMove { .. } => "cut_before_move",
        ViewRefusal::CutBeforeHostCompaction { .. } => "cut_before_host_compaction",
        ViewRefusal::CutBeforeNumbers { .. } => "cut_before_numbers",
        ViewRefusal::DuplicateInsert { .. } => "duplicate_insert",
        ViewRefusal::EditBeforeCut { .. } => "edit_before_cut",
        ViewRefusal::ForeignTag { .. } => "foreign_tag",
        ViewRefusal::OmittedPart { .. } => "omitted_part",
        ViewRefusal::RenderFailed { .. } => "render_failed",
        ViewRefusal::Rule(_) => "rule",
        ViewRefusal::RunningTool { .. } => "running_tool",
        ViewRefusal::StalePart { .. } => "stale_part",
        ViewRefusal::StaleVersion { .. } => "stale_version",
        ViewRefusal::TaggedInsert { .. } => "tagged_insert",
        ViewRefusal::UnknownAnchor { .. } => "unknown_anchor",
        ViewRefusal::UnknownMessage { .. } => "unknown_message",
        ViewRefusal::UnknownPart { .. } => "unknown_part",
        _ => "unattributed",
    }
}

pub fn collect(events: Option<&Events>, reply: &mut Reply) {
    let now = reply.generated_at_ms;
    let window = reply.window_ms;
    if let Some((coverage, entries)) =
        events.and_then(|events| Some(events.views.lock().ok()?.ring.snapshot(now, window)))
    {
        reply.findings.extend(view_findings(&coverage, &entries));
        reply.coverage.insert(VIEW_REFUSED, coverage);
    } else {
        reply.unavailable(VIEW_REFUSED, VIEW_HINT);
    }
    if let Some((coverage, entries)) =
        events.and_then(|events| Some(events.index.lock().ok()?.snapshot(now, window)))
    {
        reply.findings.extend(index_findings(&coverage, &entries));
        reply.coverage.insert(INDEX_FAILURES, coverage);
    } else {
        reply.unavailable(INDEX_FAILURES, INDEX_HINT);
    }
}

fn view_findings(coverage: &Coverage, entries: &[Arc<Entry<View>>]) -> Vec<Finding> {
    let mut groups = BTreeMap::<_, (Series, BTreeMap<&str, usize>)>::new();
    for entry in entries {
        let view = &entry.evidence;
        let (series, chats) = groups
            .entry((&view.chat.runner, &view.chat.harness, entry.code))
            .or_default();
        let streak = chats.entry(&view.chat.chat).or_default();
        if !view.recovered.load(Ordering::Relaxed) {
            *streak += 1;
        }
        series.add(entry.at, || json!({"chat_id": view.chat.chat, "view_version": view.version, "code": entry.code, "at_ms": entry.at}));
    }
    groups
        .into_iter()
        .map(|((runner, harness, code), (mut series, chats))| {
            series.coverage(coverage.since_ms);
            let stalled = chats.values().filter(|&&count| count >= 3).count();
            let severity = if stalled == 0 {
                Severity::Warn
            } else {
                Severity::Error
            };
            let mut summary = format!(
                "Runner refused {} published views ({code}) across {} chats since {}.",
                series.count,
                chats.len(),
                at(series.first)
            );
            if stalled > 0 {
                summary.push_str(&format!(
                    " {stalled} chats had at least three refusals without a later acceptance."
                ));
            }
            series.finding(
                VIEW_REFUSED,
                key(&[runner, harness, code]),
                severity,
                summary,
                VIEW_HINT,
            )
        })
        .collect()
}

fn index_findings(coverage: &Coverage, entries: &[Arc<Entry<Subject>>]) -> Vec<Finding> {
    if entries.len() < 3 {
        return Vec::new();
    }
    let mut chats = BTreeSet::new();
    let mut series = Series::default();
    for entry in entries {
        let chat = &entry.evidence;
        chats.insert((&chat.runner, &chat.harness, &chat.chat));
        series.add(entry.at, || json!({"runner": chat.runner, "harness": chat.harness, "chat_id": chat.chat, "code": entry.code, "at_ms": entry.at}));
    }
    series.coverage(coverage.since_ms);
    let summary = format!("{} background search index writes gave up across {} chats since {}; search may miss recent entries.", series.count, chats.len(), at(series.first));
    vec![series.finding(
        INDEX_FAILURES,
        "search_index".into(),
        Severity::Warn,
        summary,
        INDEX_HINT,
    )]
}
