//! Incremental session-side projection. Transcript changes carry ordinals;
//! Ordinary notices touch changed transcript ordinals only. View and summary
//! publications refresh their cached effects; unchanged payloads are shared.
use super::*;
use crate::app_read::row::{Kind, Origin, PartOrigin, PartState, Row, Size, Source, Typed};
use crate::app_read::{Breakdown, BreakdownSummaries, Header, IndexRow, Update};
use crate::summary::head::{PrintedStretch, SummaryItems};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Token-weighted provenance, in increasing order of uncertainty. Keeping it
/// beside cached rows lets labels update without rescanning the transcript.
#[derive(Clone, Copy, Default)]
struct Sources([u64; 4]);
impl Sources {
    fn add(&mut self, tokens: u64, source: Source) {
        let at = match source {
            Source::Runner => 0,
            Source::Counted => 1,
            Source::Reported => 2,
            Source::Estimate => 3,
        };
        self.0[at] += tokens;
    }
    fn adjust(&mut self, old: Self, new: Self) {
        for at in 0..4 {
            self.0[at] = self.0[at] - old.0[at] + new.0[at];
        }
    }
    fn estimated(self) -> bool {
        self.0[2] > 0 || self.0[3] > 0
    }
    fn dominant(self) -> &'static str {
        // max_by_key keeps the last equal weight: uncertainty wins a tie.
        let at = (0..4).max_by_key(|at| self.0[*at]).unwrap();
        ["runner", "counted", "reported", "estimate"][at]
    }
}

#[derive(Clone, PartialEq)]
struct PartInfo {
    id: String,
    kind: Kind,
    tag: Option<u64>,
    omitted: bool,
    tokens: u64,
    bytes: Option<u64>,
    tool: Option<String>,
    item_tokens: u64,
    source: Source,
    runner_tokens: Option<cortexkit_role_compaction::tokens::PartTokens>,
    origin: PartOrigin,
    /// A carried bound seal the runner strips at or before its signed floor.
    floor_strippable: bool,
}
#[derive(Clone)]
struct Cached {
    mid: String,
    digest: String,
    at_ms: u64,
    parts: Vec<PartInfo>,
    reasoning_measure: (u64, &'static str),
    /// Who wrote a user entry's text; the parts marked
    /// [`PartOrigin::User`] name it.
    user_origin: Option<Origin>,
    host_parts: Vec<cortexkit_role_compaction::read::HostPart>,
    row: Option<Arc<Message>>,
    raw: u64,
    user_text: [u64; 2],
    tool: u64,
    reasoning: u64,
    /// Raw, tool, reasoning, person text, then notice text provenance.
    sources: [Sources; 5],
    stamps: Stamps,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Stamps {
    parts: usize,
    tokens: u64,
}

impl Stamps {
    fn add(&mut self, other: Self) {
        self.parts += other.parts;
        self.tokens += other.tokens;
    }

    fn subtract(&mut self, other: Self) {
        self.parts -= other.parts;
        self.tokens -= other.tokens;
    }
}
#[derive(Clone)]
struct Usage {
    mid: String,
    at_ms: u64,
    prompt: Option<u64>,
}
/// One history-head insert's token counts, kept while the view replays its
/// bytes unchanged (same `since`).
#[derive(Clone)]
struct HeadSlot {
    since: u64,
    /// The whole insert.
    total: u64,
    /// Its memory, project-docs and user-profile blocks.
    counts: [u64; 3],
}

#[derive(Clone, PartialEq)]
struct Replacement {
    since: u64,
    tokens: u64,
}

/// Preview counts describe the raw source, not the parts a view still sends.
/// Follow the app index's change cursor without recounting an unchanged tail.
#[derive(Clone, Default)]
struct SummarizerCounts {
    raw: BTreeMap<u64, u64>,
    tokens: u64,
    from: Option<u64>,
}

impl SummarizerCounts {
    fn update(
        &mut self,
        index: &crate::index::Index,
        from: u64,
        reset: bool,
        reverted: Option<u64>,
        changed: &[u64],
    ) {
        if reset {
            *self = Self::default();
        }
        let from = from.max(index.base());
        while self
            .raw
            .first_key_value()
            .is_some_and(|(ordinal, _)| *ordinal < from)
        {
            self.tokens -= self.raw.pop_first().expect("raw prefix").1;
        }
        if let Some(reverted) = reverted {
            while self
                .raw
                .last_key_value()
                .is_some_and(|(ordinal, _)| *ordinal >= reverted)
            {
                self.tokens -= self.raw.pop_last().expect("reverted tail").1;
            }
        }
        let old_from = self.from.replace(from).unwrap_or(u64::MAX);
        if from < old_from {
            let entries = index.entries();
            let start = entries.partition_point(|entry| entry.ordinal < from);
            for entry in entries[start..]
                .iter()
                .take_while(|entry| entry.ordinal < old_from)
            {
                self.insert(entry);
            }
        }
        for &ordinal in changed
            .iter()
            .filter(|&&ordinal| ordinal >= from.max(old_from))
        {
            if let Some(entry) = index.at(ordinal) {
                self.insert(entry);
            }
        }
    }

    fn insert(&mut self, entry: &cortexkit_role_compaction::read::Entry) {
        let tokens = entry_tokens(entry);
        self.tokens += tokens;
        self.tokens -= self.raw.insert(entry.ordinal, tokens).unwrap_or_default();
    }

    fn totals(&self) -> (u64, u64) {
        (self.raw.len() as u64, self.tokens)
    }
}

/// The sums over the rows in [`Projection::live`]. One struct, because
/// clearing the rows clears them all: a sum left out would count every row
/// again when the rows come back.
#[derive(Clone, Copy, Default)]
struct Totals {
    raw: u64,
    /// Person text, then notice text, accounted separately from other raw content.
    user_text: [u64; 2],
    tool: u64,
    reasoning: u64,
    sources: [Sources; 5],
    queued: Stamps,
}

#[derive(Clone)]
pub(crate) struct Projection {
    pub(crate) head_read: crate::app_read::head::ReadState,
    identity: u64,
    model: String,
    live: BTreeMap<u64, Cached>,
    positions: HashMap<String, u64>,
    usages: BTreeMap<u64, Usage>,
    summarizer_counts: SummarizerCounts,
    stamped: BTreeMap<u64, Stamps>,
    totals: Totals,
    pub(crate) dirty: BTreeSet<String>,
    pub(crate) summaries_dirty: bool,
    ranges: BTreeMap<u64, u64>,
    decisions: Arc<Vec<Value>>,
    decisions_revision: u64,
    view: Option<(u64, cortexkit_role_compaction::Digest)>,
    render_dirty: bool,
    cut: Option<u64>,
    dropped: BTreeSet<lanes::PartKey>,
    dropped_messages: BTreeSet<String>,
    replacements: BTreeMap<lanes::PartKey, Replacement>,
    head: [u64; 4],
    head_slots: HashMap<String, HeadSlot>,
    /// Breakdown attribution and the saved lists it describes. A stretch
    /// change can update attribution without replacing the summary list.
    head_summaries: Arc<BreakdownSummaries>,
    head_summaries_from: Option<SummaryItems>,
    head_stretches: Arc<[Value]>,
    head_stretches_from: Option<Arc<[PrintedStretch]>>,
    base: u64,
    initialized: bool,
    /// The next update makes every row again and holds all of them.
    whole: bool,
    header: Option<Arc<Header>>,
    persisted: Option<(u64, String)>,
    snapshot_saved: Option<tokio::time::Instant>,
    snapshot_dirty: bool,
    snapshot_changed: Option<tokio::time::Instant>,
    snapshot_retry: Option<tokio::time::Instant>,
    snapshot_timer: Option<SnapshotTimer>,
    snapshot_rows: BTreeMap<String, Arc<Message>>,
    snapshot_removed: BTreeSet<String>,
    snapshot_reset: bool,
    pending_rows: BTreeMap<u64, IndexRow>,
    revert_from: Option<u64>,
    revert_dirty: Option<u64>,
    /// The signed floor's ordinal the rows were last made with: bound parts
    /// at or before it are not sent, so they count as dropped.
    signed_floor: Option<u64>,
    #[cfg(test)]
    pub(crate) rebuilt_rows: usize,
    #[cfg(test)]
    pub(crate) head_rebuilds: usize,
}

// Speculative session copies share ownership of the timer, not cancellation:
// discarding a plan must not cancel the live projection's checkpoint.
type SnapshotTimer = Arc<CancelSnapshotTimer>;

struct CancelSnapshotTimer(tokio::task::AbortHandle);

impl Drop for CancelSnapshotTimer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

const SNAPSHOT_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

impl Default for Projection {
    fn default() -> Self {
        Self {
            head_read: Default::default(),
            identity: 0,
            model: String::new(),
            live: BTreeMap::new(),
            positions: HashMap::new(),
            usages: BTreeMap::new(),
            summarizer_counts: Default::default(),
            stamped: BTreeMap::new(),
            totals: Totals::default(),
            dirty: BTreeSet::new(),
            summaries_dirty: true,
            ranges: BTreeMap::new(),
            decisions: Arc::new(Vec::new()),
            decisions_revision: u64::MAX,
            view: None,
            cut: None,
            dropped: BTreeSet::new(),
            dropped_messages: BTreeSet::new(),
            replacements: BTreeMap::new(),
            head: [0; 4],
            head_slots: HashMap::new(),
            head_summaries: Default::default(),
            head_summaries_from: None,
            head_stretches: Default::default(),
            head_stretches_from: None,
            base: 0,
            initialized: false,
            whole: false,
            render_dirty: false,
            header: None,
            persisted: None,
            snapshot_saved: None,
            snapshot_dirty: false,
            snapshot_changed: None,
            snapshot_retry: None,
            snapshot_timer: None,
            snapshot_rows: BTreeMap::new(),
            snapshot_removed: BTreeSet::new(),
            snapshot_reset: false,
            pending_rows: BTreeMap::new(),
            revert_from: None,
            revert_dirty: None,
            signed_floor: None,
            #[cfg(test)]
            rebuilt_rows: 0,
            #[cfg(test)]
            head_rebuilds: 0,
        }
    }
}
impl Projection {
    fn refresh_head_items(&mut self, source: Option<&Baseline>) {
        let summaries = source.map(|baseline| &baseline.summary_items);
        let same = match (&self.head_summaries_from, summaries) {
            (Some(from), Some(items)) => from.same(items),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.head_summaries = Arc::new(BreakdownSummaries::new(
                summaries
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| {
                                json!({
                                    "item":"summary", "compartment_id":item.compartment_id,
                                    "tier":item.tier, "tokens":item.tokens, "source":"counted"
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            ));
            self.head_summaries_from = summaries.cloned();
        }

        let stretches = source.map(|baseline| &baseline.printed_stretches);
        let same = match (&self.head_stretches_from, stretches) {
            (Some(from), Some(items)) => Arc::ptr_eq(from, items),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.head_stretches = stretches.map_or_else(Arc::default, |items| {
                items.iter().map(|stretch| {
                    json!({
                        "item":"stretch", "stretch_index":stretch.stretch_index,
                        "first_message":stretch.first_message, "last_message":stretch.last_message,
                        "form":stretch.level, "tokens":stretch.tokens, "source":"counted"
                    })
                }).collect()
            });
            self.head_stretches_from = stretches.cloned();
        }
    }

    pub(crate) fn render_changed(&mut self) {
        self.render_dirty = true;
    }
    pub(crate) fn revert(&mut self, from: u64) {
        if self.revert_dirty.is_none_or(|old| from < old) {
            self.pending_rows.retain(|ordinal, _| *ordinal < from);
        }
        self.revert_from = Some(self.revert_from.map_or(from, |old| old.min(from)));
        self.revert_dirty = Some(self.revert_dirty.map_or(from, |old| old.min(from)));
    }
    fn summarized(&self, ordinal: u64) -> bool {
        self.ranges
            .range(..=ordinal)
            .next_back()
            .is_some_and(|(_, end)| ordinal <= *end)
    }
    fn remove(&mut self, ordinal: u64) {
        if let Some(old) = self.live.remove(&ordinal) {
            self.totals.raw -= old.raw;
            for (total, old) in self.totals.user_text.iter_mut().zip(old.user_text) {
                *total -= old;
            }
            self.totals.tool -= old.tool;
            self.totals.reasoning -= old.reasoning;
            for at in 0..5 {
                self.totals.sources[at].adjust(old.sources[at], Sources::default());
            }
            if !self.summarized(ordinal) {
                self.totals.queued.subtract(old.stamps);
            }
            self.positions.remove(&old.mid);
            self.snapshot_rows.remove(&old.mid);
            self.snapshot_removed.insert(old.mid);
            self.usages.remove(&ordinal);
            self.stamped.remove(&ordinal);
        }
    }
}

impl Session {
    pub(crate) fn app_update(&mut self) -> Update {
        let mut p = std::mem::take(&mut self.app_projection);
        let model = format!(
            "{}/{}",
            self.conditions.model.provider, self.conditions.model.model
        );
        let model_changed = p.model != model;
        let counter = crate::count::Counter::for_model(Some(&model));
        p.model = model;
        #[cfg(test)]
        {
            p.rebuilt_rows = 0;
            p.head_rebuilds = 0;
        }
        let whole = std::mem::take(&mut p.whole);
        let (identity, mut changed, truncated, pruned) = self.index.app_changes();
        if model_changed || whole {
            changed.extend(self.index.entries().iter().map(|entry| entry.ordinal));
        }
        if whole {
            p.summaries_dirty = true;
            p.decisions_revision = u64::MAX;
        }
        if model_changed {
            p.head_slots.clear();
            p.replacements.clear();
        }
        if p.persisted.is_none() {
            p.persisted = Some(
                self.store
                    .as_ref()
                    .and_then(|s| s.app_index_tip(&self.key))
                    .unwrap_or((0, String::new())),
            );
        }
        if let Some(from) = truncated {
            p.revert(from);
        }
        let reset = whole || identity != p.identity;
        let newest = self
            .index
            .entries()
            .last()
            .map_or(self.cut.unwrap_or(0), |e| e.ordinal);
        if reset {
            p.snapshot_reset = true;
            p.snapshot_rows.clear();
            p.snapshot_removed.clear();
            if self.index_ready {
                let (tip, mid) = p.persisted.as_ref().expect("initialized tip");
                if *tip > newest {
                    p.revert(newest + 1);
                } else if self.index.at(*tip).is_some_and(|e| &e.mid != mid) {
                    p.revert(self.index.base());
                } else if let Some(from) = self
                    .store
                    .as_ref()
                    .and_then(|store| store.app_index_renamed(&self.key, self.index.entries()))
                {
                    // The runner gave an older message another id since the
                    // last save. Rows under the old id would stay in the
                    // store, and moving the chat to another harness is
                    // refused when a stored id isn't in the runner's list.
                    p.revert(from);
                }
            }
            p.live.clear();
            p.positions.clear();
            p.usages.clear();
            p.stamped.clear();
            p.totals = Totals::default();
            p.identity = identity;
        }
        let reverted = p.revert_dirty.take();
        if let Some(from) = reverted {
            let removed: Vec<_> = p.live.range(from..).map(|(ordinal, _)| *ordinal).collect();
            for ordinal in removed {
                p.remove(ordinal);
            }
        }
        if let Some(base) = pruned {
            let removed: Vec<_> = p.live.range(..base).map(|(ordinal, _)| *ordinal).collect();
            for ordinal in removed {
                p.remove(ordinal);
            }
        }
        let from = self.summarized_through().map_or(1, |ordinal| ordinal + 1);
        p.summarizer_counts
            .update(&self.index, from, reset, reverted, &changed);
        let through = p
            .revert_from
            .map(|from| from.saturating_sub(1))
            .unwrap_or_else(|| p.persisted.as_ref().unwrap().0);
        for ordinal in changed {
            let Some(entry) = self.index.at(ordinal) else {
                continue;
            };
            if p.live.get(&ordinal).is_some_and(|old| old.mid != entry.mid) {
                p.remove(ordinal);
            }
            p.positions.insert(entry.mid.clone(), ordinal);
            let reasoning: Vec<_> = crate::neutral::carried_parts(entry)
                .filter(|part| matches!(part.body, PartBody::Reasoning { .. }))
                .collect();
            let measure = lanes::reasoning_measure(entry, &reasoning);
            let user_origin =
                (entry.role == cortexkit_role_compaction::read::Role::User).then(|| {
                    if let Some(notice) = &entry.notice {
                        Origin::Notice {
                            sender: notice.sender.as_str().into(),
                            speaks_for: entry.speaks_for.as_ref().map(|agent| {
                                (
                                    agent.agent_id.as_str().into(),
                                    agent.name.as_deref().map(Into::into),
                                )
                            }),
                        }
                    } else if let Some(agent) = &entry.speaks_for {
                        Origin::Agent {
                            agent_id: agent.agent_id.as_str().into(),
                            name: agent.name.as_deref().map(Into::into),
                        }
                    } else {
                        Origin::Person
                    }
                });
            let row = p.live.entry(ordinal).or_insert_with(|| Cached {
                mid: entry.mid.clone(),
                digest: String::new(),
                at_ms: entry.written_at,
                parts: Vec::new(),
                reasoning_measure: (0, "estimate"),
                user_origin: None,
                host_parts: Vec::new(),
                row: None,
                raw: 0,
                user_text: [0; 2],
                tool: 0,
                reasoning: 0,
                sources: [Sources::default(); 5],
                stamps: Stamps::default(),
            });
            if model_changed
                || row.row.is_none()
                || row.digest != entry.digest
                || row.reasoning_measure != measure
                || row.user_origin != user_origin
                || row.host_parts != entry.host_parts
                || row
                    .parts
                    .iter()
                    .zip(crate::neutral::all_parts(entry))
                    .any(|(old, new)| old.runner_tokens != new.tokens || old.omitted != new.omitted)
            {
                let mut weights = reasoning_weights(&reasoning, measure.0).into_iter();
                row.parts = crate::neutral::all_parts(entry)
                    .map(|part| {
                        let (item_tokens, source) = if part.omitted {
                            (0, Source::Counted)
                        } else if matches!(part.body, PartBody::Reasoning { .. }) {
                            (
                                weights.next().expect("reasoning part weight"),
                                measured_source(measure.1),
                            )
                        } else {
                            item_tokens(part, counter)
                        };
                        PartInfo {
                            id: part.id.clone(),
                            kind: kind(&part.body),
                            tag: part.tag,
                            omitted: part.omitted,
                            tokens: if matches!(part.body, PartBody::Reasoning { .. }) {
                                item_tokens
                            } else {
                                crate::tokens::part(part)
                            },
                            item_tokens,
                            source,
                            runner_tokens: part.tokens,
                            floor_strippable: crate::neutral::carries_part(part)
                                && crate::neutral::seal_binds_prefix(&part.seal),
                            origin: if let Some(fact) = crate::neutral::host_part(entry, part) {
                                PartOrigin::Host(fact.host_code.as_deref().map(Into::into))
                            } else if matches!(part.body, PartBody::Text { .. })
                                && user_origin.is_some()
                            {
                                PartOrigin::User
                            } else {
                                PartOrigin::None
                            },
                            tool: match &part.body {
                                PartBody::Tool(tool) => Some(tool.name.clone()),
                                _ => None,
                            },
                            bytes: match &part.body {
                                PartBody::Text { text } => Some(text.len() as u64),
                                PartBody::Reasoning { text_bytes, .. } => *text_bytes,
                                PartBody::Tool(tool) => tool.output_bytes,
                                _ => None,
                            },
                        }
                    })
                    .collect();
                row.digest = entry.digest.to_string();
                row.reasoning_measure = measure;
                row.user_origin = user_origin;
                row.host_parts = entry.host_parts.clone();
                p.dirty.insert(entry.mid.clone());
            }
            row.at_ms = entry.written_at;
            if let Some(usage) = entry.usage {
                p.usages.insert(
                    ordinal,
                    Usage {
                        mid: entry.mid.clone(),
                        at_ms: entry.completed_at.unwrap_or(entry.written_at),
                        prompt: usage.prompt_tokens,
                    },
                );
            } else {
                p.usages.remove(&ordinal);
            }
            if ordinal > through {
                p.pending_rows.insert(
                    ordinal,
                    IndexRow {
                        mid: entry.mid.clone(),
                        ordinal,
                        at_ms: entry.written_at,
                    },
                );
            }
        }
        let summaries_changed = if p.summaries_dirty {
            // Only the summaries' ordinals are read here. The app reads take
            // the summaries themselves from `mc.db`.
            p.ranges = summary_ranges(
                self.summary_index()
                    .iter()
                    .map(|c| (c.start_message, c.end_message)),
            );
            p.totals.queued = p
                .stamped
                .iter()
                .filter(|(ordinal, _)| !p.summarized(**ordinal))
                .fold(Stamps::default(), |mut sum, (_, count)| {
                    sum.add(*count);
                    sum
                });
            p.summaries_dirty = false;
            true
        } else {
            false
        };
        let (view, cut) = self
            .unconfirmed
            .first()
            .map_or((self.latest.as_ref(), self.cut), |pending| {
                (pending.before.latest.as_ref(), pending.before.cut)
            });
        let cut = if self.serves_no_view(view) { None } else { cut };
        let rendered = self.rendered_view(view);
        let view = rendered.as_deref();
        let view_changed = model_changed
            || std::mem::take(&mut p.render_dirty)
            || reset
            || !p.initialized
            || p.cut != cut
            || p.view.as_ref().map(|(v, h)| (*v, h)) != view.map(|v| (v.version, &v.checksum));
        if view_changed {
            let mut dropped = BTreeSet::new();
            let mut messages = BTreeSet::new();
            let mut replacements = BTreeMap::new();
            for edit in view.map(|v| v.edits.as_slice()).unwrap_or_default() {
                match &edit.op {
                    EditOp::Drop {
                        mid,
                        part: Some(part),
                    } => {
                        dropped.insert((mid.clone(), part.clone()));
                    }
                    EditOp::Drop { mid, part: None } => {
                        messages.insert(mid.clone());
                    }
                    EditOp::Replace {
                        mid,
                        part,
                        field,
                        value,
                        ..
                    } => {
                        if matches!(field.as_str(), "text" | "output") {
                            if let Some(text) = value.as_str() {
                                let key = (mid.clone(), part.clone());
                                let tokens = p
                                    .replacements
                                    .get(&key)
                                    .filter(|old| old.since == edit.since)
                                    .map_or_else(|| counter.count(text), |old| old.tokens);
                                replacements.insert(
                                    key,
                                    Replacement {
                                        since: edit.since,
                                        tokens,
                                    },
                                );
                            }
                        }
                        let info = p
                            .positions
                            .get(mid)
                            .and_then(|ord| p.live.get(ord))
                            .and_then(|row| row.parts.iter().find(|info| &info.id == part));
                        let permanent = info.is_none_or(|info| match (info.kind, field.as_str()) {
                            (Kind::File, "text") => true,
                            (Kind::Text, "text") | (Kind::Tool, "output") => {
                                info.tag.map(|tag| format!("[dropped §{tag}§]")).as_deref()
                                    == value.as_str()
                            }
                            (Kind::Tool, _) => false,
                            _ => true,
                        });
                        if permanent {
                            dropped.insert((mid.clone(), part.clone()));
                        }
                    }
                    _ => {}
                }
            }
            p.dirty.extend(
                p.dropped
                    .symmetric_difference(&dropped)
                    .map(|key| key.0.clone()),
            );
            p.dirty
                .extend(p.dropped_messages.symmetric_difference(&messages).cloned());
            for key in p.replacements.keys().chain(replacements.keys()) {
                if p.replacements.get(key) != replacements.get(key) {
                    p.dirty.insert(key.0.clone());
                }
            }
            if p.cut != cut {
                let end = p.cut.unwrap_or(0).max(cut.unwrap_or(0));
                p.dirty
                    .extend(p.live.range(..=end).map(|(_, row)| row.mid.clone()));
            }
            p.dropped = dropped;
            p.dropped_messages = messages;
            p.replacements = replacements;
            p.cut = cut;
            p.view = view.map(|view| (view.version, view.checksum.clone()));
            // The head is counted in the reading model's vocabulary, as the
            // head composer counts it against its budgets.
            let (head, rebuilt) = head_counts(view, &mut p.head_slots, counter);
            p.head = head;
            #[cfg(test)]
            {
                p.head_rebuilds = rebuilt;
            }
            #[cfg(not(test))]
            let _ = rebuilt;
        }
        // A moved signed floor changes which reasoning is sent in every row
        // with signed parts at or before it, old floor or new.
        let signed_floor = self.signed_floor();
        if p.signed_floor != signed_floor {
            let end = p.signed_floor.max(signed_floor).unwrap_or(0);
            p.dirty.extend(
                p.live
                    .range(..=end)
                    .filter(|(_, row)| row.parts.iter().any(|part| part.floor_strippable))
                    .map(|(_, row)| row.mid.clone()),
            );
            p.signed_floor = signed_floor;
        }
        let mut rows = Vec::new();
        for mid in std::mem::take(&mut p.dirty) {
            let Some(ordinal) = p.positions.get(&mid).copied() else {
                continue;
            };
            let summarized = p.summarized(ordinal);
            let cached = p.live.get_mut(&ordinal).expect("live position");
            p.totals.raw -= cached.raw;
            for (total, old) in p.totals.user_text.iter_mut().zip(cached.user_text) {
                *total -= old;
            }
            p.totals.tool -= cached.tool;
            p.totals.reasoning -= cached.reasoning;
            if !summarized {
                p.totals.queued.subtract(cached.stamps);
            }
            let (message, raw, tool, reasoning, user_text, stamps, sources) = message(
                self,
                cached,
                ordinal,
                &p.dropped,
                &p.dropped_messages,
                &p.replacements,
                cut,
            );
            cached.raw = raw;
            cached.user_text = user_text;
            cached.tool = tool;
            cached.reasoning = reasoning;
            cached.stamps = stamps;
            for (at, source) in sources.iter().enumerate() {
                p.totals.sources[at].adjust(cached.sources[at], *source);
            }
            cached.sources = sources;
            p.totals.raw += raw;
            for (total, count) in p.totals.user_text.iter_mut().zip(user_text) {
                *total += count;
            }
            p.totals.tool += tool;
            p.totals.reasoning += reasoning;
            if !summarized {
                p.totals.queued.add(stamps);
            }
            if stamps.parts == 0 {
                p.stamped.remove(&ordinal);
            } else {
                p.stamped.insert(ordinal, stamps);
            }
            let message = Arc::new(message);
            cached.row = Some(message.clone());
            rows.push((mid, message));
            #[cfg(test)]
            {
                p.rebuilt_rows += 1;
            }
        }
        // Attribute only the applied baseline, even if a newer record is pending.
        let baseline = self
            .unconfirmed
            .first()
            .map_or(self.baseline.as_deref(), |pending| {
                pending.before.baseline.as_deref()
            });
        p.refresh_head_items(baseline);
        let memory_count = baseline.map_or(0, |b| b.seen.len());
        let usage = p.usages.last_key_value().map(|(_, usage)| usage);
        let at = usage.map(|usage| usage.at_ms);
        let provider = self.conditions.last_prompt_tokens.or_else(|| {
            // After a stale reading the newest step's own usage is that same
            // stale request, so it doesn't stand in for the stored reading.
            usage.and_then(|u| u.prompt).filter(|_| !self.reading_stale)
        });
        let surface = |name, counted: Option<cortexkit_role_compaction::tokens::SurfaceTokens>| {
            counted.map_or(PartTokens::unknown(name), |counted| PartTokens {
                part: name,
                tokens: Some(counted.count),
                estimate: !counted.exact,
            })
        };
        let attributed = |name, tokens, sources: Sources| PartTokens {
            part: name,
            tokens: Some(tokens),
            estimate: sources.estimated(),
        };
        let counted = |name, tokens| PartTokens {
            part: name,
            tokens: Some(tokens),
            estimate: false,
        };
        let notes = surface("notes", self.notes.measured);
        let notes_known = !self.notes.is_empty();
        let mut parts = vec![
            surface("system_prompt", self.surface_tokens.0),
            surface("tool_definitions", self.surface_tokens.1),
            counted("memory", p.head[0]),
            counted("project_docs", p.head[1]),
            counted("user_profile", p.head[2]),
            counted("history_summaries", p.head[3]),
            attributed("history_raw", p.totals.raw, p.totals.sources[0]),
            attributed("tool_calls_results", p.totals.tool, p.totals.sources[1]),
            attributed("reasoning", p.totals.reasoning, p.totals.sources[2]),
            counted("last_user_message", 0),
            attributed("user_messages", p.totals.user_text[0], p.totals.sources[3]),
            attributed("notices", p.totals.user_text[1], p.totals.sources[4]),
        ];
        if notes_known {
            parts.push(notes);
        }
        // The window the apps scale to is the usable one, as the standalone
        // plugin reports it: the model's window less the output reserve.
        let mut breakdown = breakdown(
            &parts,
            provider,
            crate::pass::usable_window(&self.conditions),
        );
        let mut sources = Sources::default();
        for source in p.totals.sources {
            sources.adjust(Sources::default(), source);
        }
        sources.add(p.head.iter().sum(), Source::Counted);
        for surface in [
            self.surface_tokens.0,
            self.surface_tokens.1,
            self.notes.measured,
        ]
        .into_iter()
        .flatten()
        {
            sources.add(surface.count, Source::Runner);
        }
        breakdown["estimation_source"] = json!(sources.dominant());
        breakdown["managed"] = json!({"value":!self.tools_only&&!self.suspended});
        breakdown["as_of"] = json!({"step_ref":usage.map(|u|&u.mid),"at_ms":at});
        breakdown["parts"][2]["count"] = json!(memory_count);
        let mut items = vec![
            json!({"item":"system_prompt","tokens":parts[0].tokens,"source":if self.surface_tokens.0.is_some() {"runner"} else {"estimate"}}),
            json!({"item":"tool_definitions","tokens":parts[1].tokens,"source":if self.surface_tokens.1.is_some() {"runner"} else {"estimate"}}),
        ];
        if notes_known {
            items.push(json!({"item":"notes","tokens":self.notes.measured.map(|counted|counted.count),"source":if self.notes.measured.is_some() {"runner"} else {"estimate"}}));
        }
        for (item, tokens) in ["memory", "project_docs", "user_profile"]
            .into_iter()
            .zip(p.head)
        {
            items.push(json!({"item":item,"tokens":tokens,"source":"counted"}));
        }
        items.extend(p.head_stretches.iter().cloned());
        // The summary items follow these, shared from one list rather than
        // copied into each update ([`Breakdown`]).
        breakdown["items"] = json!(items);
        let mut summaries = p.head_summaries.clone();
        if self.tools_only || self.suspended {
            breakdown["total"] = Value::Null;
            breakdown["context_window"] = Value::Null;
            breakdown["parts"] = json!([]);
            breakdown["items"] = json!([]);
            summaries = Default::default();
            breakdown["unattributed"] = Value::Null;
            breakdown["estimation_source"] = Value::Null;
        }
        let mut meta = json!({"session_id":self.key.session,"compartment_count":self.summaries.len(),"newest_compartment_at_ms":self.summaries.last().map(|c|c.created_at),"queued_stamp_count":p.totals.queued.parts,"compartment_in_progress":self.summarizing,"historian_failure_count":self.app.failures,"historian_last_error":self.app.last_error,
            "historian_last_error_at_ms":self.app.last_error_at_ms,
            "historian_failures_since_success":self.app.failures_since_success,
             "memory_block_count":memory_count,"cache_ttl":null,"last_response_time_ms":at,"is_subagent":!self.features.summarizer,"last_input_tokens":provider,"execute_threshold":{"percentage":self.threshold.0,"tokens":(crate::pass::usable_window(&self.conditions) as f64 * self.threshold.0 / 100.0).floor() as u64,"source":self.threshold.1}});
        if let Some(packs) = &self.app_memory_packs {
            meta["memory_packs"] = packs.clone();
        }
        let header = Header {
            base: self.index.base(),
            newest,
            ready: self.index_ready,
            meta,
            breakdown: Breakdown::new(breakdown, summaries),
            window: Some(crate::app_read::status::Counts {
                queued_tokens: p.totals.queued.tokens,
                through_message: self.summaries.last().map(|summary| summary.end_message),
            }),
        };
        let header = if let Some(old) = p.header.as_ref().filter(|old| old.as_ref() == &header) {
            old.clone()
        } else {
            Arc::new(header)
        };
        p.header = Some(header.clone());
        let decisions = if p.decisions_revision != self.app_decisions_revision {
            p.decisions = Arc::new(self.app_decisions.clone());
            p.decisions_revision = self.app_decisions_revision;
            Some(p.decisions.clone())
        } else {
            None
        };
        let update = Update {
            head: {
                let mut head = p.head_read.clone();
                head.counter = Some(counter);
                head.model = Some(p.model.as_str().into());
                head.accepts_images = self.conditions.accepts_images;
                head
            },
            key: self.key.clone(),
            header,
            rows,
            reset_from: if reset {
                Some(self.index.base())
            } else {
                reverted
            },
            prune_before: if p.base != self.index.base() {
                Some(self.index.base())
            } else {
                pruned
            },
            summaries_changed,
            decisions,
            reverted: reverted.is_some(),
            whole,
        };
        // Publishing consumes the projection's row dirtiness every update, but
        // checkpoints may wait a minute or fail. Retain the latest changed rows
        // independently until a transaction commits successfully.
        p.snapshot_rows.extend(update.rows.iter().cloned());
        let changed =
            !update.rows.is_empty() || update.reset_from.is_some() || update.prune_before.is_some();
        p.snapshot_dirty |= changed;
        if changed {
            p.snapshot_changed = Some(tokio::time::Instant::now());
        }
        p.base = self.index.base();
        p.initialized = true;
        self.app_projection = p;
        update
    }

    /// Send the apps what changed. The view decisions that changed are left to
    /// the save of the session's state that follows ([`Session::save_state`]),
    /// so that both take one commit.
    pub(crate) fn app_publish_update(&mut self, app: &crate::app_read::AppRead, checkpoint: bool) {
        let _timing = crate::notice_cost_timing::span("app.projection");
        let old_base = self.app_projection.base;
        let initialized = self.app_projection.initialized;
        self.app_projection.whole = app.wants_whole(&self.key);
        let update = self.app_update();
        // Checkpoint the counts at the worker's publication boundary, not
        // when merely constructing a projection from an existing view.
        self.app_refresh_summarizer_checkpoint();
        let checkpoint = checkpoint
            || (initialized && old_base != self.index.base())
            || update.reverted
            // Rows that can't be read stay in the store until these replace
            // them.
            || update.whole
            || (self.app_projection.snapshot_dirty
                && self
                    .app_projection
                    .snapshot_saved
                    .is_none_or(|saved| saved.elapsed() >= std::time::Duration::from_secs(60)));
        self.app_persist_index();
        if checkpoint {
            self.app_save_snapshot();
        }
        app.update_with_summarizer(update, self.summarizer_projection());
    }

    pub(crate) fn app_refresh_summarizer_checkpoint(&mut self) {
        let counts = self
            .index_ready
            .then(|| self.app_projection.summarizer_counts.totals());
        self.refresh_summarizer_status(counts);
    }

    pub(crate) fn app_save_snapshot(&mut self) {
        if !self.app_projection.initialized {
            self.app_update();
        }
        if let Some(store) = &self.store {
            let p = &self.app_projection;
            let checkpoint = crate::app_read::persistence::Checkpoint::new(
                p.header.as_ref().expect("projection header"),
                p.snapshot_rows
                    .iter()
                    .map(|(mid, row)| (mid.as_str(), row.as_ref())),
                p.snapshot_removed.iter().map(String::as_str),
                p.snapshot_reset,
            );
            match store.save_app_checkpoint(&self.key, &checkpoint) {
                Ok(()) => {
                    self.app_projection.snapshot_saved = Some(tokio::time::Instant::now());
                    self.app_projection.snapshot_dirty = false;
                    self.app_projection.snapshot_changed = None;
                    self.app_projection.snapshot_retry = None;
                    self.app_projection.snapshot_timer = None;
                    self.app_projection.snapshot_rows.clear();
                    self.app_projection.snapshot_removed.clear();
                    self.app_projection.snapshot_reset = false;
                }
                Err(error) => {
                    // Keep the delta, but a busy store must not make an overdue
                    // timer retry continuously between session jobs.
                    self.app_projection.snapshot_retry =
                        Some(tokio::time::Instant::now() + SNAPSHOT_DELAY);
                    tracing::warn!(
                        %error,
                        "ck-mc: app reads: saving a checkpoint snapshot failed"
                    );
                }
            }
        }
    }

    pub(crate) fn app_snapshot_deadline(&self) -> Option<tokio::time::Instant> {
        let p = &self.app_projection;
        (self.store.is_some() && p.snapshot_dirty && p.snapshot_timer.is_none())
            .then(|| {
                p.snapshot_changed.map(|changed| {
                    let due = changed + SNAPSHOT_DELAY;
                    p.snapshot_retry.map_or(due, |retry| due.max(retry))
                })
            })
            .flatten()
    }

    pub(crate) fn app_arm_snapshot(&mut self, timer: tokio::task::AbortHandle) {
        self.app_projection.snapshot_timer = Some(Arc::new(CancelSnapshotTimer(timer)));
    }

    pub(crate) fn app_checkpoint_if_due(&mut self, flush: bool) {
        self.app_projection.snapshot_timer = None;
        if self.app_projection.snapshot_dirty
            && (flush
                || self
                    .app_snapshot_deadline()
                    .is_some_and(|deadline| deadline <= tokio::time::Instant::now()))
        {
            self.app_save_snapshot();
        }
    }

    #[cfg(test)]
    pub(crate) fn app_age_snapshot(&mut self) {
        self.app_projection.snapshot_saved = Some(tokio::time::Instant::now() - SNAPSHOT_DELAY);
    }

    fn app_persist_index(&mut self) {
        let p = &mut self.app_projection;
        if p.pending_rows.is_empty() && p.revert_from.is_none() {
            return;
        }
        let rows: Vec<_> = p.pending_rows.values().cloned().collect();
        if let Some(store) = &self.store {
            if let Err(error) = store.save_app_index(&self.key, &rows, p.revert_from) {
                tracing::warn!(%error, "ck-mc: app reads: saving the app index failed");
                return;
            }
            p.persisted = Some(
                rows.last()
                    .map(|row| (row.ordinal, row.mid.clone()))
                    .unwrap_or_else(|| {
                        store.app_index_tip(&self.key).unwrap_or((0, String::new()))
                    }),
            );
        } else if let Some(last) = rows.last() {
            p.persisted = Some((last.ordinal, last.mid.clone()));
        }
        p.pending_rows.clear();
        p.revert_from = None;
    }

    pub(crate) fn app_persist_cut(&mut self, entries: &[cortexkit_role_compaction::read::Entry]) {
        let Some(store) = &self.store else {
            return;
        };
        let p = &mut self.app_projection;
        if p.persisted.is_none() {
            p.persisted = Some(store.app_index_tip(&self.key).unwrap_or((0, String::new())));
            if let Some(from) = store.app_index_renamed(&self.key, entries) {
                p.revert(from);
            }
        }
        let through = p
            .revert_from
            .map(|from| from.saturating_sub(1))
            .unwrap_or_else(|| p.persisted.as_ref().unwrap().0);
        for entry in entries.iter().filter(|entry| entry.ordinal > through) {
            p.pending_rows.insert(
                entry.ordinal,
                IndexRow {
                    mid: entry.mid.clone(),
                    ordinal: entry.ordinal,
                    at_ms: entry.written_at,
                },
            );
        }
        self.app_persist_index();
    }

    #[cfg(test)]
    pub(super) fn app_materialize(&self) -> Snapshot {
        let p = &self.app_projection;
        let h = p.header.as_ref().expect("projection header");
        Snapshot {
            key: self.key.clone(),
            base: h.base,
            newest: h.newest,
            ready: h.ready,
            meta: h.meta.clone(),
            breakdown: h.breakdown.clone(),
            window: h.window,
            // The replica reads this index from `mc.db`; a session
            // without one still shows its summaries this way.
            compartments: self
                .summaries
                .iter()
                .map(|c| crate::app_read::summaries::Summary {
                    sequence: c.sequence,
                    first_message_id: c.start_message_id.as_str().into(),
                    last_message_id: c.end_message_id.as_str().into(),
                    first_message_ordinal: c.start_message,
                    last_message_ordinal: c.end_message,
                })
                .collect(),
            messages: p
                .live
                .values()
                .filter_map(|cached| {
                    cached
                        .row
                        .as_ref()
                        .map(|row| (cached.mid.clone(), Arc::clone(row)))
                })
                .collect(),
            decisions: (*p.decisions).clone(),
        }
    }

    pub(crate) fn app_prune_stamps(&mut self, keys: impl IntoIterator<Item = lanes::PartKey>) {
        for key in keys {
            self.app_projection.dirty.insert(key.0.clone());
            if !self.queued.contains(&key)
                && !self
                    .unconfirmed
                    .iter()
                    .any(|pending| pending.before.queued.contains(&key))
            {
                self.app.stamps.remove(&key);
            }
        }
    }
}

fn message(
    session: &mut Session,
    cached: &Cached,
    ordinal: u64,
    dropped: &BTreeSet<lanes::PartKey>,
    messages: &BTreeSet<String>,
    replacements: &BTreeMap<lanes::PartKey, Replacement>,
    cut: Option<u64>,
) -> (Message, u64, u64, u64, [u64; 2], Stamps, [Sources; 5]) {
    let mut stamps = Stamps::default();
    let mut raw = 0;
    let mut user_text = [0; 2];
    let mut tool = 0;
    let mut reasoning = 0;
    let mut tagged = 0;
    let mut parts = Vec::with_capacity(cached.parts.len());
    let mut sources = [Sources::default(); 5];
    let before = session
        .unconfirmed
        .first()
        .map(|pending| &pending.before.queued);
    let cut = cut.is_some_and(|cut| ordinal <= cut);
    // The runner strips bound parts at or before its signed floor, so the
    // model never sees them: they count like parts a view dropped.
    let floor = session.signed_floor().is_some_and(|floor| ordinal <= floor);
    for part in &cached.parts {
        tagged += u64::from(!part.omitted && part.tag.is_some());
        let key = (cached.mid.clone(), part.id.clone());
        let removed = cut
            || messages.contains(&cached.mid)
            || dropped.contains(&key)
            || (floor && part.floor_strippable);
        let queued = !part.omitted
            && (session.queued.contains(&key)
                || before.is_some_and(|queued| queued.contains(&key)));
        let (tokens, source) = if part.omitted
            || cut
            || messages.contains(&cached.mid)
            || (removed && part.kind == Kind::Reasoning)
        {
            (0, Source::Counted)
        } else if let Some(replacement) = replacements.get(&key) {
            (replacement.tokens, Source::Counted)
        } else if removed {
            (0, Source::Counted)
        } else {
            (part.item_tokens, part.source)
        };
        let size = Size {
            bytes: part.bytes,
            tokens: part.tokens,
        };
        let state = if removed && cut {
            PartState::Cut
        } else if removed {
            PartState::Dropped { size }
        } else if queued {
            stamps.add(Stamps {
                parts: 1,
                tokens: size.tokens,
            });
            PartState::Stamped {
                at_ms: session.app.stamps.get(&key).copied(),
                size,
            }
        } else {
            PartState::Live
        };
        if !queued {
            session.app.stamps.remove(&key);
        }
        if !removed && !part.omitted {
            if part.kind == Kind::Tool {
                tool += part.tokens;
                sources[1].add(part.tokens, source);
            } else if part.kind == Kind::Reasoning {
                reasoning += tokens;
                sources[2].add(tokens, source);
            } else if let (PartOrigin::User, Some(origin)) = (&part.origin, &cached.user_origin) {
                let category = usize::from(!origin.is_person());
                user_text[category] += part.tokens;
                sources[3 + category].add(part.tokens, source);
            } else {
                raw += part.tokens;
                sources[0].add(part.tokens, source);
            }
        }
        parts.push(crate::app_read::row::Part {
            id: part.id.as_str().into(),
            kind: part.kind,
            tokens,
            source,
            state,
            origin: part.origin.clone(),
            tool: part.tool.as_deref().map(Into::into),
            // A dropped call counts as gone, as in the breakdown: when its
            // stub stays in the request, that stub is small.
            call_tokens: (part.kind == Kind::Tool).then(|| {
                if removed || part.omitted {
                    0
                } else {
                    part.tokens.saturating_sub(part.item_tokens)
                }
            }),
        });
    }
    let row = Row::Typed(Typed::new(
        tagged,
        parts,
        cached.user_origin.as_ref(),
        &cached.host_parts,
    ));
    // Only rows that need the additive field use the existing JSON form.
    // Ordinary rows still use the same compact checkpoint layout.
    let row = if cached.parts.iter().any(|part| part.omitted) {
        let mut value = row.to_value(&cached.mid);
        let items = value["items"].as_array_mut().expect("typed row items");
        for (item, part) in items.iter_mut().zip(&cached.parts) {
            if part.omitted {
                item["not_sent"] = json!(true);
            }
        }
        Row::from(value)
    } else {
        row
    };
    (
        Message {
            ordinal,
            at_ms: cached.at_ms,
            row,
        },
        raw,
        tool,
        reasoning,
        user_text,
        stamps,
        sources,
    )
}

fn reasoning_weights(reasoning: &[&cortexkit_role_compaction::part::Part], cost: u64) -> Vec<u64> {
    let sizes: Vec<u128> = reasoning
        .iter()
        .map(|part| match &part.body {
            PartBody::Reasoning { text_bytes, .. } => text_bytes.unwrap_or(0) as u128,
            _ => 0,
        })
        .collect();
    let total: u128 = sizes.iter().sum();
    let mut remaining = cost;
    sizes
        .iter()
        .enumerate()
        .map(|(at, size)| {
            // Visible sizes apportion the entry's replay cost, not just the
            // exposed text. Opaque-only entries split evenly; the last part
            // takes all rounding remainder so the shares always sum exactly.
            let share = if at + 1 == sizes.len() {
                remaining
            } else {
                (cost as u128 * size)
                    .checked_div(total)
                    .map_or_else(|| cost / sizes.len() as u64, |share| share as u64)
            };
            remaining -= share;
            share
        })
        .collect()
}

fn item_tokens(
    part: &cortexkit_role_compaction::part::Part,
    counter: crate::count::Counter,
) -> (u64, Source) {
    use cortexkit_role_compaction::tokens::PartTokens;
    match (&part.body, part.tokens) {
        (PartBody::Tool(tool), counts) => (
            crate::tokens::tool_result(part, tool),
            if matches!(counts, Some(PartTokens::Tool(_))) {
                Source::Runner
            } else {
                Source::Estimate
            },
        ),
        (PartBody::Text { .. } | PartBody::File(_), Some(PartTokens::Count(_))) => {
            (crate::tokens::part(part), Source::Runner)
        }
        (PartBody::Text { text }, _) => (counter.count(text), Source::Counted),
        _ => (crate::tokens::part(part), Source::Estimate),
    }
}

/// The source of a reasoning measure ([`lanes::reasoning_measure`]), which
/// names one of the sources the apps know.
fn measured_source(name: &str) -> Source {
    match name {
        "runner" => Source::Runner,
        "counted" => Source::Counted,
        "reported" => Source::Reported,
        _ => Source::Estimate,
    }
}

fn kind(body: &PartBody) -> Kind {
    match body {
        PartBody::Text { .. } => Kind::Text,
        PartBody::Reasoning { .. } => Kind::Reasoning,
        PartBody::Tool(_) => Kind::Tool,
        PartBody::File(_) => Kind::File,
        PartBody::Opaque(_) => Kind::Opaque,
        _ => Kind::Opaque,
    }
}

/// The union of the summaries' message ranges, each given by its first and
/// last ordinal.
fn summary_ranges(summaries: impl Iterator<Item = (i64, i64)>) -> BTreeMap<u64, u64> {
    // Older summaries can share message boundaries. Cache their union so
    // messages already summarized are excluded from pending part removals,
    // regardless of overlapping ranges or row order.
    let mut spans: Vec<_> = summaries
        .map(|(start, end)| (start as u64, end as u64))
        .collect();
    spans.sort_unstable();
    let mut merged = Vec::<(u64, u64)>::new();
    for (start, end) in spans {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged.into_iter().collect()
}

fn head_counts(
    view: Option<&View>,
    slots: &mut HashMap<String, HeadSlot>,
    counter: crate::count::Counter,
) -> ([u64; 4], usize) {
    // An insert retains its `since` version while its bytes are replayed.
    // Dropping a conversation part must not re-count the unchanged large head.
    let mut previous = std::mem::take(slots);
    let mut rebuilt = 0;
    for edit in view.map(|view| view.edits.as_slice()).unwrap_or_default() {
        let EditOp::Insert { message, .. } = &edit.op else {
            continue;
        };
        let slot = previous
            .remove(&message.id)
            .filter(|slot| slot.since == edit.since)
            .unwrap_or_else(|| {
                rebuilt += 1;
                let text = message.texts.join("\n");
                HeadSlot {
                    since: edit.since,
                    total: counter.count(&text),
                    counts: [
                        block_tokens(&text, "project-memory", counter)
                            + block_tokens(&text, "workspace-memory", counter)
                            + block_tokens(&text, "memory-updates", counter),
                        block_tokens(&text, "project-docs", counter),
                        block_tokens(&text, "user-profile", counter),
                    ],
                }
            });
        slots.insert(message.id.clone(), slot);
    }
    let mut counts = [0; 3];
    let mut total = 0;
    for slot in slots.values() {
        total += slot.total;
        for (sum, value) in counts.iter_mut().zip(slot.counts) {
            *sum += value;
        }
    }
    // The history summaries are what the head holds besides those blocks.
    (
        [
            counts[0],
            counts[1],
            counts[2],
            total.saturating_sub(counts.iter().sum()),
        ],
        rebuilt,
    )
}
