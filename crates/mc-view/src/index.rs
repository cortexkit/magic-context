//! ck-mc's index of a session's transcript: every entry in compact form (text
//! in full; tool outputs, reasoning and media as sizes), in transcript order.
//! It is the "what the model is working with" half of ck-mc's picture of a
//! session; the other half is the view the runner applies.
//!
//! The index only grows from the runner's notices and reads. The newest
//! message can still be written, and an older one can receive a tool result.
//! Other content changes mean the transcript changed under ck-mc, and the
//! index is rebuilt from a read.
//!
//! It holds the transcript from a base ordinal on: once a view replaces the
//! older messages with their summaries, ck-mc forgets everything before the
//! last message the view cuts (see [`Index::prune_before`]). What the model
//! no longer sees needs no index, so a session's index, and the work each
//! notice does over it, stays the size of the model's window however long
//! the session runs. The few readers of older messages (the summarizer,
//! `ctx_expand`) read them from the runner.

use cortexkit_role_compaction::part::{Part, PartBody, ToolStatus};
use cortexkit_role_compaction::read::{Cursor, Entry, Role};
use std::{collections::BTreeSet, sync::Arc};

/// Whether `new` is `held` with only tool parts changed: the same parts in
/// the same order, each the same or a tool part (its status, result, or a
/// reminder that rode on its result: a message a module asked the runner to
/// deliver with the next tool result, `session.send` with `tool_result`
/// delivery).
fn only_tool_results_changed(held: &Entry, new: &Entry) -> bool {
    held.role == new.role
        && held.parts.len() == new.parts.len()
        && held.parts.iter().zip(&new.parts).all(|(old, new)| {
            old.id == new.id
                && (old.digest == new.digest
                    || matches!(
                        (&old.body, &new.body),
                        (PartBody::Tool(old), PartBody::Tool(new)) if old.call_id == new.call_id
                    ))
        })
}

/// Whether `new` is `held` as the runner serves it once it can no longer
/// establish the entry's part numbers (compaction contract T9, T10 and W7):
/// marked `numbers_unknown`, with the same role, notice and parts (same ids
/// and part digests) but its numbered parts without tags. Dropping the tags
/// changes the entry digest, yet it is the same stored message, never an
/// edit or a revert.
fn lost_its_numbers(held: &Entry, new: &Entry) -> bool {
    new.numbers_unknown && held.notice == new.notice && same_words(held, new)
}

/// Whether the runner only corrected who a message came from: a person's
/// message it had marked as a module's notice, or the other way round. The
/// mark is part of the digest, but it changes no word of the request.
fn only_the_notice_mark_changed(held: &Entry, new: &Entry) -> bool {
    held.notice != new.notice
        && held.numbers_unknown == new.numbers_unknown
        && same_words(held, new)
}

fn same_words(held: &Entry, new: &Entry) -> bool {
    held.mid == new.mid
        && held.role == new.role
        && held.parts.len() == new.parts.len()
        && held
            .parts
            .iter()
            .zip(&new.parts)
            .all(|(old, new)| old.id == new.id && old.digest == new.digest)
}

/// The cut message held by its ordinal and id alone, without its content.
///
/// A runner can refuse to read the history before the window it serves,
/// and the cut message (the last message the applied view removes) is the
/// newest message of that history. The index normally holds it as its first
/// entry, because the cut and view validation need it: the view the runner
/// applies cuts through it. When it cannot be read and the first message
/// after it is proven unchanged, the anchor stands in its place: it names
/// the cut message for the readers that need only that, and is never
/// content (not searched, stored, published, tagged, counted or edited).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutAnchor {
    pub ordinal: u64,
    pub mid: String,
}

/// The transcript from the cut message on.
///
/// Invariant: an index that starts at the cut holds the cut message either
/// as its first entry or as its [`CutAnchor`], never both. The anchor is not
/// among `entries`: those start at the entry after it, so a reader of the
/// entries never sees it, and only the readers that ask for the anchor by
/// name ([`Index::cut_anchor`]) do. An anchored index with no entry after
/// the cut message ends nowhere ([`Index::ends_at`]), so it is never ready.
#[derive(Clone, Debug)]
pub struct Index {
    /// The ordinal of `entries[0]`, or of the next entry when empty.
    /// Ordinals count from 1. With an anchor, the ordinal after it.
    base: u64,
    /// The cut message, when it stands in front of `entries` without its
    /// content: its ordinal is `base - 1`.
    anchor: Option<CutAnchor>,
    entries: Arc<Vec<Entry>>,
    /// The token family the held entries' counts were made in (compaction
    /// contract W4.11): the family named by the last page or notice that
    /// carried counts.
    family: Option<String>,
    app_identity: u64,
    app_changed: std::collections::BTreeSet<u64>,
    app_truncated: Option<u64>,
    app_pruned: Option<u64>,
    positions: std::collections::HashMap<String, u64>,
    running: BTreeSet<u64>,
    summary_changed: Option<u64>,
    /// The ordinal of the newest held entry marked `numbers_unknown`. Kept
    /// as entries arrive so a pass need not scan the whole window for it.
    numbers_unknown_through: Option<u64>,
    /// Where the runner last said its closed messages end (compaction
    /// contract SH1).
    sealed_through: Option<u64>,
    /// The furthest message that closing, or taking back into use, has
    /// changed while this index was held.
    resealed_through: Option<u64>,
}

/// An empty index that holds the whole transcript, from its first entry.
impl Default for Index {
    fn default() -> Self {
        Self::starting_at(1)
    }
}

/// Forget an entry's token counts: they belong to a family the index no
/// longer holds, or came without the family that gives them meaning.
fn clear_counts(entry: &mut Entry) {
    entry.reasoning_tokens = None;
    for part in &mut entry.parts {
        part.tokens = None;
        if let PartBody::Tool(tool) = &mut part.body {
            for ride in tool.delivered_mut() {
                ride.tokens = None;
            }
        }
    }
}

fn note_running(running: &mut BTreeSet<u64>, entry: &Entry) {
    if entry.parts.iter().any(
        |part| matches!(&part.body, PartBody::Tool(tool) if tool.status == ToolStatus::Running),
    ) {
        running.insert(entry.ordinal);
    } else {
        running.remove(&entry.ordinal);
    }
}

/// Take `new`'s counts into `held`, the same message with the same content.
/// Counts sit outside the checksum, so they can arrive after the message, or
/// change when the family does; a count `new` lacks is kept. Says whether
/// any count changed.
fn refresh_counts(held: &mut Entry, new: &Entry) -> bool {
    let mut changed = false;
    if new.reasoning_tokens.is_some() && held.reasoning_tokens != new.reasoning_tokens {
        held.reasoning_tokens = new.reasoning_tokens;
        changed = true;
    }
    for (held, new) in held.parts.iter_mut().zip(&new.parts) {
        if held.id != new.id {
            continue;
        }
        if new.tokens.is_some() && held.tokens != new.tokens {
            held.tokens = new.tokens;
            changed = true;
        }
        if let (PartBody::Tool(held), PartBody::Tool(new)) = (&mut held.body, &new.body) {
            for (held, new) in held
                .delivered_mut()
                .iter_mut()
                .zip(new.delivered().unwrap_or_default())
            {
                if new.tokens.is_some() && held.tokens != new.tokens {
                    held.tokens = new.tokens;
                    changed = true;
                }
            }
        }
    }
    changed
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many parts were read on this thread to find tag numbers.
    pub static PARTS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The parts that carry the tag numbers a call named, by number.
#[derive(Default)]
pub struct Tagged<'a>(std::collections::HashMap<u64, (&'a Entry, &'a Part)>);

impl<'a> Tagged<'a> {
    pub fn get(&self, tag: u64) -> Option<(&'a Entry, &'a Part)> {
        self.0.get(&tag).copied()
    }

    /// Look in `entries` for those of `tags` not found yet. The first part
    /// that carries a number is the one it names.
    pub fn find_in(&mut self, entries: &'a [Entry], tags: &[u64]) {
        let mut wanted: std::collections::HashSet<u64> = tags
            .iter()
            .copied()
            .filter(|tag| !self.0.contains_key(tag))
            .collect();
        for entry in entries {
            for part in crate::neutral::carried_parts(entry) {
                if wanted.is_empty() {
                    return;
                }
                #[cfg(any(test, feature = "test-support"))]
                PARTS_READ.set(PARTS_READ.get() + 1);
                if let Some(tag) = part.tag.filter(|tag| wanted.remove(tag)) {
                    self.0.insert(tag, (entry, part));
                }
            }
        }
    }
}

/// What adding entries did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extend {
    /// The entries continued the index (or repeated what it holds).
    Continued,
    /// The first new entry is beyond the end: something was missed.
    Gap,
    /// An entry differs from what the index holds at its ordinal in a way
    /// the contract does not allow for a stored message (compaction contract P5): it is another
    /// message, or more than a tool result changed.
    Diverged,
}

impl Index {
    /// An empty index that holds the transcript from `base` on.
    pub fn starting_at(base: u64) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            base,
            anchor: None,
            entries: Arc::new(Vec::new()),
            family: None,
            app_identity: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            app_changed: Default::default(),
            app_truncated: None,
            app_pruned: None,
            positions: Default::default(),
            running: Default::default(),
            summary_changed: Some(base),
            numbers_unknown_through: None,
            sealed_through: None,
            resealed_through: None,
        }
    }

    /// An empty index whose cut message, at `ordinal`, is held by its anchor:
    /// reads fill it from the entry after the cut message.
    pub fn anchored(ordinal: u64, mid: String) -> Self {
        let mut index = Self::starting_at(ordinal + 1);
        index.anchor = Some(CutAnchor { ordinal, mid });
        index
    }

    /// The cut message held without its content, if the index holds it so.
    pub fn cut_anchor(&self) -> Option<&CutAnchor> {
        self.anchor.as_ref()
    }

    /// The first ordinal the index stands for: the anchor's, or the base.
    pub fn start(&self) -> u64 {
        self.anchor
            .as_ref()
            .map_or(self.base, |anchor| anchor.ordinal)
    }

    /// The newest held entry the runner serves without part numbers
    /// (`numbers_unknown`). Every view must cut through it or a later entry
    /// (compaction contract T11).
    pub fn numbers_unknown_through(&self) -> Option<&Entry> {
        self.at(self.numbers_unknown_through?)
    }

    /// Take the runner's statement of where its closed messages end. Closing
    /// a message, and taking it back into use, gives its parts other ids and
    /// can change its digest and role, but it stays the same message
    /// (compaction contract SH4, SH6). The runner closes nothing after the
    /// applied cut, so that is at most the message the index starts with.
    pub fn note_sealed_through(&mut self, through: Option<u64>) {
        if self.sealed_through != through {
            self.resealed_through = self.resealed_through.max(self.sealed_through).max(through);
            self.sealed_through = through;
        }
    }

    /// Find the newest marked entry again after entries were removed or
    /// replaced; the incremental record can't tell what came before it.
    fn recount_numbers_unknown(&mut self) {
        self.numbers_unknown_through = self
            .entries
            .iter()
            .rev()
            .find(|entry| entry.numbers_unknown)
            .map(|entry| entry.ordinal);
    }

    fn note_numbers_unknown(&mut self, entry: &Entry) {
        if entry.numbers_unknown {
            self.numbers_unknown_through = self.numbers_unknown_through.max(Some(entry.ordinal));
        }
    }

    /// The first ordinal the index holds an entry for (or will, while
    /// empty). An anchor stands before it ([`Index::start`]).
    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The trigger cache has its own change cursor. Readers of application
    /// data consume a separate cursor, so neither can hide an invalidation
    /// from the other.
    pub fn summary_changes(&mut self) -> (u64, Option<u64>) {
        (self.app_identity, self.summary_changed.take())
    }

    /// The token family the held counts were made in.
    pub fn token_family(&self) -> Option<&str> {
        self.family.as_deref()
    }

    /// The ordinal of the held entry `mid`, if the index holds it.
    pub fn ordinal_of(&self, mid: &str) -> Option<u64> {
        self.positions.get(mid).copied()
    }

    /// Where a view's cut through `mid` sits: the ordinal of the held entry
    /// `mid`, or of the cut message when only its anchor holds it. For the
    /// readers that place a cut (applying it, checking it against a floor,
    /// adopting a runner's view), never for content: the anchor has none.
    pub fn cut_ordinal_of(&self, mid: &str) -> Option<u64> {
        match &self.anchor {
            Some(anchor) if anchor.mid == mid => Some(anchor.ordinal),
            _ => self.ordinal_of(mid),
        }
    }

    /// Share the held window with asynchronous readers without copying its
    /// entries. Later mutations copy only if a reader still holds a snapshot.
    pub fn snapshot(&self) -> Arc<Vec<Entry>> {
        self.entries.clone()
    }

    pub fn cursor(&self) -> Option<Cursor> {
        self.entries
            .last()
            .map(|entry| Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone()))
    }

    /// Whether the index ends exactly where the runner says the transcript
    /// ends. An anchored index holding no entry ends nowhere: the anchor has
    /// no digest to compare, and an index that is ready with an anchor holds
    /// at least the entry after it.
    pub fn ends_at(&self, newest: Option<&Cursor>) -> bool {
        if self.anchor.is_some() && self.entries.is_empty() {
            return false;
        }
        self.cursor().as_ref() == newest
    }

    /// Add entries in transcript order. Stops at the first one that does not
    /// fit and says why; entries before it are kept.
    pub fn extend(&mut self, incoming: impl IntoIterator<Item = Entry>) -> Extend {
        self.extend_counted(incoming, None)
    }

    /// [`Index::extend`] with the token family the page or notice named for
    /// the counts its entries carry. As the contract asks of a reader, a new
    /// family discards every count held in another one (they are estimated
    /// until the runner sends new ones), and counts that arrive without a
    /// family are dropped. A response with no family carries no counts and
    /// leaves the held ones alone.
    pub fn extend_counted(
        &mut self,
        incoming: impl IntoIterator<Item = Entry>,
        family: Option<&str>,
    ) -> Extend {
        if let Some(family) = family.filter(|family| self.family.as_deref() != Some(*family)) {
            self.summary_changed = Some(self.base);
            Arc::make_mut(&mut self.entries)
                .iter_mut()
                .for_each(clear_counts);
            // Every message's weights changed, and the apps show them.
            self.app_changed
                .extend(self.entries.iter().map(|entry| entry.ordinal));
            self.family = Some(family.to_owned());
        }
        for mut entry in incoming {
            if family.is_none() {
                clear_counts(&mut entry);
            }
            let next = self.base + self.entries.len() as u64;
            // The cut message itself, read while its anchor stands: the same
            // message takes the anchor's place, so the index holds it as one
            // that was read; another message at its ordinal is a change, as
            // for a held entry.
            if let Some(anchor) = self.anchor.as_ref().filter(|a| a.ordinal == entry.ordinal) {
                if anchor.mid != entry.mid {
                    return Extend::Diverged;
                }
                self.anchor = None;
                self.base = entry.ordinal;
                self.summary_changed = Some(entry.ordinal);
                self.app_changed.insert(entry.ordinal);
                self.positions.insert(entry.mid.clone(), entry.ordinal);
                note_running(&mut self.running, &entry);
                self.note_numbers_unknown(&entry);
                Arc::make_mut(&mut self.entries).insert(0, entry);
                continue;
            }
            // Before the base: a message the view already cut.
            if entry.ordinal < self.base {
                continue;
            }
            if entry.ordinal == next {
                self.summary_changed = Some(
                    self.summary_changed
                        .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                );
                self.app_changed.insert(entry.ordinal);
                self.positions.insert(entry.mid.clone(), entry.ordinal);
                note_running(&mut self.running, &entry);
                self.note_numbers_unknown(&entry);
                Arc::make_mut(&mut self.entries).push(entry);
                continue;
            }
            if entry.ordinal > next {
                return Extend::Gap;
            }
            let held = &mut Arc::make_mut(&mut self.entries)[(entry.ordinal - self.base) as usize];
            if held.digest != entry.digest && lost_its_numbers(held, &entry) {
                // The runner fixed this stretch as unknown-number after the
                // index took it (compaction contract W7): the held copy takes
                // the served form, tags gone and the new digest, and keeps
                // everything else, so nothing after it is read or indexed
                // again. The metadata below is then refreshed as for any
                // repeat.
                held.digest = entry.digest.clone();
                held.numbers_unknown = true;
                for (held, new) in held.parts.iter_mut().zip(&entry.parts) {
                    held.tag = new.tag;
                }
                self.summary_changed = Some(
                    self.summary_changed
                        .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                );
                self.app_changed.insert(entry.ordinal);
                self.numbers_unknown_through =
                    self.numbers_unknown_through.max(Some(entry.ordinal));
            }
            if held.digest != entry.digest && only_the_notice_mark_changed(held, &entry) {
                held.digest = entry.digest.clone();
                held.notice = entry.notice.clone();
                // Whose words these are decides what a summary says and what
                // the apps show.
                self.summary_changed = Some(
                    self.summary_changed
                        .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                );
                self.app_changed.insert(entry.ordinal);
            }
            if held.digest == entry.digest && held.mid == entry.mid {
                // The host's finish stamp can arrive after the message was
                // first read. It isn't part of the transcript, so it only
                // fills in the held copy.
                if entry.completed_at.is_some() && held.completed_at != entry.completed_at {
                    held.completed_at = entry.completed_at;
                    self.app_changed.insert(entry.ordinal);
                }
                // Attribution may be backfilled without changing a digest. Once
                // stored, its write-time identity and display name stay frozen.
                if held.speaks_for.is_none() && entry.speaks_for.is_some() {
                    self.summary_changed = Some(
                        self.summary_changed
                            .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                    );
                    held.speaks_for = entry.speaks_for.clone();
                    self.app_changed.insert(entry.ordinal);
                }
                // Host facts can first arrive on an unchanged stored entry.
                // Both summary semantics and app attribution must be refreshed.
                if !entry.host_parts.is_empty() && held.host_parts != entry.host_parts {
                    self.summary_changed = Some(
                        self.summary_changed
                            .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                    );
                    held.host_parts = entry.host_parts.clone();
                    self.app_changed.insert(entry.ordinal);
                }
                // An unchanged entry can gain frames, including a list in
                // place of the legacy fact. An omitted fact does not erase
                // words already verified against these same bytes.
                if (held.host_frame != entry.host_frame || held.host_frames != entry.host_frames)
                    && crate::neutral::has_verified_host_frames(&entry)
                {
                    if !crate::neutral::verified_host_frames(held)
                        .eq(crate::neutral::verified_host_frames(&entry))
                    {
                        self.summary_changed = Some(
                            self.summary_changed
                                .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                        );
                        self.app_changed.insert(entry.ordinal);
                    }
                    held.host_frame = entry.host_frame.clone();
                    held.host_frames = entry.host_frames.clone();
                }
                if refresh_counts(held, &entry) {
                    self.summary_changed = Some(
                        self.summary_changed
                            .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                    );
                    self.app_changed.insert(entry.ordinal);
                }
                continue;
            }
            // The newest message may still be written; an older one changes
            // only when one of its tool calls gets its result, or a reminder
            // rides on that result (compaction contract P5), even when the
            // host stored the result in a later message.
            let newest = entry.ordinal + 1 == next;
            let resealed = self
                .resealed_through
                .is_some_and(|through| entry.ordinal <= through);
            if held.mid == entry.mid
                && (newest || resealed || only_tool_results_changed(held, &entry))
            {
                self.summary_changed = Some(
                    self.summary_changed
                        .map_or(entry.ordinal, |old| old.min(entry.ordinal)),
                );
                self.app_changed.insert(entry.ordinal);
                let was_marked = held.numbers_unknown;
                note_running(&mut self.running, &entry);
                *held = entry;
                if was_marked || held.numbers_unknown {
                    self.recount_numbers_unknown();
                }
                continue;
            }
            return Extend::Diverged;
        }
        Extend::Continued
    }

    /// Validate a named read of an older held entry before passing it to
    /// `extend_counted`. A named read must not append, replace an entry's id,
    /// or accept edits to its stored words other than tool results.
    pub fn can_refresh_held(&self, entry: &Entry) -> bool {
        self.at(entry.ordinal).is_some_and(|held| {
            held.mid == entry.mid
                && (held.digest == entry.digest
                    || only_tool_results_changed(held, entry)
                    || lost_its_numbers(held, entry)
                    || only_the_notice_mark_changed(held, entry))
        })
    }

    /// Forget every entry from `ordinal` on. An ordinal before the base
    /// empties the index; the caller decides where it starts again.
    pub fn truncate(&mut self, ordinal: u64) {
        // A change that reaches the cut message removes its anchor too: the
        // index is then empty from the cut message on, as one that held it.
        if let Some(anchor) = self.anchor.take_if(|anchor| ordinal <= anchor.ordinal) {
            self.base = anchor.ordinal;
        }
        self.summary_changed = Some(self.summary_changed.map_or(ordinal, |old| old.min(ordinal)));
        for entry in self
            .entries
            .iter()
            .skip(ordinal.saturating_sub(self.base) as usize)
        {
            self.positions.remove(&entry.mid);
        }
        self.app_truncated = Some(self.app_truncated.map_or(ordinal, |old| old.min(ordinal)));
        self.running.retain(|running| *running < ordinal);
        Arc::make_mut(&mut self.entries).truncate(ordinal.saturating_sub(self.base) as usize);
        if self
            .numbers_unknown_through
            .is_some_and(|marked| marked >= ordinal)
        {
            self.recount_numbers_unknown();
        }
    }

    /// End the index at `newest` if it holds exactly that message. The
    /// transcript then lost only messages after it: what came before a
    /// message doesn't change while the message is the same.
    pub fn cut_back_to(&mut self, newest: Option<&Cursor>) -> bool {
        let Some(newest) = newest else {
            return false;
        };
        let held = self
            .at(newest.ordinal)
            .is_some_and(|entry| entry.mid == newest.mid && entry.digest == newest.digest);
        if held {
            self.truncate(newest.ordinal + 1);
        }
        held
    }

    /// Forget every entry before `ordinal`, which becomes the base. Returns
    /// the entries forgotten.
    pub fn prune_before(&mut self, ordinal: u64) -> Vec<Entry> {
        // A cut past the anchor's message lets the anchor go with the rest.
        let anchor_gone = self
            .anchor
            .take_if(|anchor| anchor.ordinal < ordinal)
            .is_some();
        let count = (ordinal.saturating_sub(self.base) as usize).min(self.entries.len());
        self.base += count as u64;
        if count > 0 || anchor_gone {
            self.summary_changed = Some(self.base);
            self.app_pruned = Some(self.base);
        }
        let gone: Vec<_> = Arc::make_mut(&mut self.entries).drain(..count).collect();
        for entry in &gone {
            self.positions.remove(&entry.mid);
        }
        self.running.retain(|running| *running >= self.base);
        if self
            .numbers_unknown_through
            .is_some_and(|marked| marked < self.base)
        {
            self.recount_numbers_unknown();
        }
        gone
    }

    /// Where a read that brings the index up to date starts: after this
    /// ordinal, so the newest held entry (which may still change) is read
    /// again; `None` reads from the transcript's start.
    pub fn read_after(&self) -> Option<u64> {
        let first = match self.entries.last() {
            Some(newest) => newest
                .ordinal
                .min(self.changeable_from().unwrap_or(u64::MAX)),
            None => self.base,
        };
        first.checked_sub(1).filter(|after| *after > 0)
    }

    /// The oldest held entry that may still change (compaction contract P5):
    /// one with a tool call still running, or the newest assistant message
    /// on, whose results may yet carry a reminder that rides on them. A read
    /// from here sees every change a notice could not carry.
    pub fn changeable_from(&self) -> Option<u64> {
        [self.running.first().copied(), self.newest_assistant()]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn newest_assistant(&self) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.role == Role::Assistant)
            .map(|entry| entry.ordinal)
    }

    /// Held entries with at least one running tool call, oldest first.
    pub fn running_entries(&self) -> impl Iterator<Item = &Entry> {
        self.running.iter().filter_map(|ordinal| self.at(*ordinal))
    }

    /// The entry and part that carry tag number `tag`.
    pub fn find_tag(&self, tag: u64) -> Option<(&Entry, &Part)> {
        self.entries.iter().find_map(|entry| {
            crate::neutral::carried_parts(entry)
                .find(|part| {
                    #[cfg(any(test, feature = "test-support"))]
                    PARTS_READ.set(PARTS_READ.get() + 1);
                    part.tag == Some(tag)
                })
                .map(|part| (entry, part))
        })
    }

    /// [`Index::find_tag`] for each of `tags` in one walk over the entries:
    /// a call can name a thousand of them.
    pub fn find_tags(&self, tags: &[u64]) -> Tagged<'_> {
        let mut tagged = Tagged::default();
        tagged.find_in(&self.entries, tags);
        tagged
    }

    /// The entry and part with these ids.
    pub fn find(&self, mid: &str, part: &str) -> Option<(&Entry, &Part)> {
        let entry = self.at(*self.positions.get(mid)?)?;
        let part = crate::neutral::all_parts(entry).find(|candidate| candidate.id == part)?;
        Some((entry, part))
    }

    /// Tag numbers of the newest `count` tool parts, newest first.
    pub fn newest_tool_tags(&self, count: usize) -> Vec<u64> {
        self.entries
            .iter()
            .rev()
            .flat_map(|entry| crate::neutral::carried_parts(entry).rev())
            .filter(|part| matches!(part.body, PartBody::Tool(_)))
            .filter_map(|part| part.tag)
            .take(count)
            .collect()
    }

    pub fn app_changes(&mut self) -> (u64, Vec<u64>, Option<u64>, Option<u64>) {
        (
            self.app_identity,
            std::mem::take(&mut self.app_changed).into_iter().collect(),
            self.app_truncated.take(),
            self.app_pruned.take(),
        )
    }

    pub fn at(&self, ordinal: u64) -> Option<&Entry> {
        ordinal
            .checked_sub(self.base)
            .and_then(|at| self.entries.get(at as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entries `from..`, three numbered parts each. A number can stand twice,
    /// and a part the host never renders keeps its number without naming
    /// anything.
    fn tagged(from: u64, count: u64) -> Vec<Entry> {
        (from..from + count)
            .map(|n| {
                let parts = (0..3)
                    .map(|slot| {
                        let tag = if n.is_multiple_of(11) {
                            n
                        } else {
                            n * 3 + slot
                        };
                        let mut part = crate::neutral::part(
                            format!("m{n}:p{slot}"),
                            (n % 7 != slot).then_some(tag),
                            Seal::None,
                            PartBody::Text {
                                text: "words".into(),
                            },
                        );
                        part.omitted = n % 5 == slot;
                        part
                    })
                    .collect();
                Entry::new(n, format!("m{n}"), Role::User, 0, parts)
            })
            .collect()
    }

    /// A call that names many numbers finds the parts that looking for one
    /// number at a time finds, first in the index, then among the messages
    /// read from the runner.
    #[test]
    fn many_tags_are_found_like_one_at_a_time() {
        let mut index = Index::starting_at(400);
        index.extend(tagged(400, 300));
        let mut older = Index::default();
        older.extend(tagged(1, 399));
        let archived = older.entries();
        for (from, to) in [(1, 60), (1_150, 1_250), (1_200, 1_200), (1_900, 2_400)] {
            let tags: Vec<u64> = (from..=to).rev().collect();
            let mut found = index.find_tags(&tags);
            for &tag in &tags {
                assert_eq!(found.get(tag), index.find_tag(tag), "tag {tag}");
            }
            found.find_in(archived, &tags);
            for &tag in &tags {
                assert_eq!(
                    found.get(tag),
                    index.find_tag(tag).or_else(|| older.find_tag(tag)),
                    "tag {tag} with the older messages"
                );
            }
        }
    }

    /// The newest thousand numbers of an index of ten thousand parts: one
    /// look at a time read more than nine million parts.
    #[test]
    fn many_tags_are_found_in_one_walk() {
        let mut index = Index::default();
        index.extend((1..=5_000).map(|n| {
            let parts = (0..2)
                .map(|slot| {
                    crate::neutral::part(
                        format!("m{n}:p{slot}"),
                        Some(n * 2 + slot - 1),
                        Seal::None,
                        PartBody::Text {
                            text: "words".into(),
                        },
                    )
                })
                .collect();
            Entry::new(n, format!("m{n}"), Role::User, 0, parts)
        }));
        let tags: Vec<u64> = (9_001..=10_000).collect();
        PARTS_READ.set(0);
        let found = index.find_tags(&tags);
        assert!(tags.iter().all(|tag| found.get(*tag).is_some()));
        assert_eq!(PARTS_READ.get(), 10_000);
        // Nothing is read once every number is found.
        PARTS_READ.set(0);
        assert!(index.find_tags(&[1]).get(1).is_some());
        assert_eq!(PARTS_READ.get(), 1);
    }

    #[test]
    fn speaks_for_backfills_without_divergence_and_keeps_the_write_time_identity() {
        let original = entry(1, "m1", "relayed words");
        let mut marked = original.clone();
        marked.speaks_for = Some(
            serde_json::from_value(serde_json::json!({"agent_id":"peer", "name":"Mason"})).unwrap(),
        );
        // The same planned next view must serialize identically after metadata
        // appears on an existing entry, including its content preconditions.
        let next_view = |entry: &Entry| {
            use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
            use cortexkit_role_compaction::view::{EditOp, InsertAt, InsertedMessage};
            let op = EditOp::Insert {
                at: InsertAt::Start,
                message: InsertedMessage::new("history", Role::User, vec!["summary".into()]),
            };
            let replace = EditOp::Replace {
                mid: entry.mid.clone(),
                part: entry.parts[0].id.clone(),
                field: "text".into(),
                value: serde_json::json!("shortened relay"),
                expect: entry.parts[0].digest.clone(),
            };
            crate::view_builder::next_view(
                None,
                std::slice::from_ref(entry),
                vec![op, replace],
                &ProviderRules::new(SignedParts::None, EditCost::Suffix),
                2,
                |_| false,
            )
            .unwrap()
            .unwrap()
        };
        assert_eq!(
            cortexkit_role_compaction::read::entry_digest(
                original.role.clone(),
                original.notice.as_ref(),
                &original.parts
            ),
            cortexkit_role_compaction::read::entry_digest(
                marked.role.clone(),
                marked.notice.as_ref(),
                &marked.parts
            )
        );
        assert_eq!(
            serde_json::to_vec(&next_view(&original)).unwrap(),
            serde_json::to_vec(&next_view(&marked)).unwrap()
        );
        let mut index = Index::default();
        index.extend([original.clone()]);
        index.app_changes();
        assert_eq!(index.extend([marked.clone()]), Extend::Continued);
        assert_eq!(index.entries()[0].speaks_for, marked.speaks_for);
        assert_eq!(index.entries()[0].digest, original.digest);
        assert_eq!(index.app_changes().1, vec![1]);
        index.extend([original]);
        assert_eq!(index.entries()[0].speaks_for, marked.speaks_for);
    }

    #[test]
    fn shared_window_snapshots_are_zero_copy_and_survive_later_mutation() {
        let mut index = Index::default();
        index.extend(vec![entry(1, "a", "first")]);
        let snapshot = index.snapshot();
        assert!(
            std::ptr::eq(index.entries(), snapshot.as_slice()),
            "handoff copied held entries"
        );
        assert!(Arc::ptr_eq(&snapshot, &index.snapshot()));
        index.extend(vec![entry(2, "b", "second")]);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(index.entries().len(), 2);
        index.prune_before(2);
        assert_eq!(snapshot[0].mid, "a");
        assert_eq!(index.entries()[0].mid, "b");
    }
    use cortexkit_role_compaction::part::Seal;

    fn entry(ordinal: u64, mid: &str, text: &str) -> Entry {
        let parts = vec![crate::neutral::part(
            format!("{mid}:p0"),
            Some(ordinal),
            Seal::None,
            PartBody::Text { text: text.into() },
        )];
        Entry::new(ordinal, mid, Role::User, 0, parts)
    }

    /// A runner had served a person's message as a notice of the app that sent
    /// it, and later serves the same message without the mark.
    #[test]
    fn a_corrected_notice_mark_replaces_the_held_one_without_a_changed_transcript() {
        use cortexkit_role_compaction::read::NoticeOrigin;
        let words = entry(2, "m2", "please count the words");
        let marked = words.clone().with_notice(NoticeOrigin::new("chat-app"));
        assert_ne!(words.digest, marked.digest);
        let (first, last) = (entry(1, "m1", "first"), entry(3, "m3", "last"));
        for (held, served) in [(&marked, &words), (&words, &marked)] {
            let mut index = Index::default();
            index.extend([first.clone(), held.clone(), last.clone()]);
            index.app_changes();
            index.summary_changes();
            assert_eq!(index.extend([served.clone()]), Extend::Continued);
            assert_eq!(index.entries()[1], *served);
            assert_eq!(index.entries()[2], last);
            assert_eq!(index.app_changes().1, vec![2]);
            assert_eq!(index.summary_changes().1, Some(2));
            // Served again, nothing is left to do.
            assert_eq!(index.extend([served.clone()]), Extend::Continued);
            assert_eq!(index.summary_changes().1, None);
        }
        // Other words, another id or fewer parts are a changed transcript still.
        let mut other_id = words.clone();
        other_id.mid = "m9".into();
        for changed in [entry(2, "m2", "other words"), other_id] {
            let mut index = Index::default();
            index.extend([first.clone(), marked.clone(), last.clone()]);
            assert_eq!(index.extend([changed]), Extend::Diverged);
        }
    }

    #[test]
    fn a_repeated_message_fills_in_its_finish_stamp() {
        let mut index = Index::default();
        index.extend([entry(1, "a", "one")]);
        assert_eq!(index.entries()[0].completed_at, None);
        let mut finished = entry(1, "a", "one");
        finished.completed_at = Some(42);
        assert_eq!(index.extend([finished]), Extend::Continued);
        assert_eq!(index.entries()[0].completed_at, Some(42));
    }

    fn counted(ordinal: u64, mid: &str, text: &str, count: u64) -> Entry {
        let mut entry = entry(ordinal, mid, text);
        entry.parts[0].tokens = Some(cortexkit_role_compaction::tokens::PartTokens::count(count));
        entry
    }

    fn counts(index: &Index) -> Vec<u64> {
        index
            .entries()
            .iter()
            .map(|entry| crate::tokens::part(&entry.parts[0]))
            .collect()
    }

    #[test]
    fn runner_counts_are_kept_per_family_and_estimated_without_one() {
        let mut index = Index::default();
        // "one two three four" estimates to 5 at four bytes a token.
        let text = "one two three four";
        index.extend_counted([counted(1, "a", text, 4)], Some("claude-v5/1"));
        assert_eq!(counts(&index), [4]);
        // A repeat that brings no count keeps the held one; one that brings a
        // count refreshes it.
        index.extend_counted([entry(1, "a", text)], Some("claude-v5/1"));
        assert_eq!(counts(&index), [4]);
        index.extend_counted([counted(1, "a", text, 3)], Some("claude-v5/1"));
        assert_eq!(counts(&index), [3]);
        // A response with no family carries no counts: held ones stay, and
        // counts on its entries are dropped.
        index.extend_counted([counted(2, "b", text, 9)], None);
        assert_eq!(counts(&index), [3, 5]);
        // A new family discards every count held in the old one.
        index.extend_counted([counted(3, "c", text, 7)], Some("o200k/1"));
        assert_eq!(counts(&index), [5, 5, 7]);
    }

    #[test]
    fn ride_counts_arriving_later_refresh_without_content_changes() {
        use cortexkit_role_compaction::part::Delivered;
        use cortexkit_role_compaction::tokens::TokenCount;

        let mut message = call(1, "a", true);
        let PartBody::Tool(tool) = &mut message.parts[0].body else {
            unreachable!()
        };
        tool.set_delivered(vec![Delivered::new("sender", "ride")]);
        let uncounted = message.clone();
        let mut index = Index::default();
        index.extend_counted([message.clone()], Some("family-a"));
        assert_eq!(counts(&index), [4]);

        let PartBody::Tool(tool) = &mut message.parts[0].body else {
            unreachable!()
        };
        tool.delivered_mut()[0].tokens = Some(TokenCount::new(9));
        assert_eq!(
            index.extend_counted([message], Some("family-a")),
            Extend::Continued
        );
        assert_eq!(counts(&index), [12]);
        index.extend_counted([uncounted], None);
        assert_eq!(counts(&index), [12]);
    }

    #[test]
    fn entries_extend_repeat_or_update_only_the_newest_message() {
        let mut index = Index::default();
        assert_eq!(
            index.extend([entry(1, "a", "one"), entry(2, "b", "two")]),
            Extend::Continued
        );
        // A repeat changes nothing.
        assert_eq!(index.extend([entry(2, "b", "two")]), Extend::Continued);
        // The newest message may change.
        assert_eq!(
            index.extend([entry(2, "b", "two, done")]),
            Extend::Continued
        );
        assert_eq!(index.find_tag(2).unwrap().0.mid, "b");
        // An older one may not, unless only a tool result changed, nor may a
        // different message at a known ordinal.
        assert_eq!(index.extend([entry(1, "a", "changed")]), Extend::Diverged);
        assert_eq!(index.extend([entry(2, "c", "other")]), Extend::Diverged);
        assert_eq!(index.extend([entry(4, "d", "later")]), Extend::Gap);
        index.truncate(2);
        assert_eq!(index.cursor().unwrap().mid, "a");
    }

    /// An assistant message with one `read` call, running or completed.
    fn call(ordinal: u64, mid: &str, done: bool) -> Entry {
        let status = if done { "completed" } else { "running" };
        let mut tool = serde_json::json!({
            "id": "p0", "kind": "tool", "call_id": "c1", "name": "read",
            "input": {}, "status": status, "digest": status,
        });
        if done {
            tool["output_bytes"] = 4.into();
        }
        let parts = vec![serde_json::from_value(tool).unwrap()];
        Entry::new(ordinal, mid, Role::Assistant, 0, parts)
    }

    #[test]
    fn an_older_call_takes_its_result_after_later_messages() {
        let mut index = Index::default();
        index.extend([call(1, "a", false), entry(2, "b", "meanwhile")]);
        assert_eq!(index.changeable_from(), Some(1));
        assert_eq!(index.read_after(), None, "a read covers the running call");
        // The result arrives in place, after a later message was stored.
        assert_eq!(index.extend([call(1, "a", true)]), Extend::Continued);
        assert!(matches!(
            &index.entries()[0].parts[0].body,
            PartBody::Tool(tool) if tool.status == ToolStatus::Completed
        ));
        // Anything else changing in an older message still diverges.
        assert_eq!(index.extend([entry(1, "a", "text now")]), Extend::Diverged);
    }

    #[test]
    fn pruning_a_running_call_keeps_the_read_inside_the_window() {
        let mut index = Index::default();
        index.extend([
            entry(1, "a", "start"),
            call(2, "b", false),
            entry(3, "c", "meanwhile"),
            entry(4, "d", "cut"),
            entry(5, "e", "continue"),
        ]);
        assert_eq!(index.changeable_from(), Some(2));
        assert_eq!(index.read_after(), Some(1));

        index.prune_before(4);
        assert_eq!(index.base(), 4);
        assert_eq!(index.changeable_from(), None);
        assert_eq!(index.read_after(), Some(4));
    }

    #[test]
    fn undoing_a_running_call_leaves_only_the_user_tail_to_read() {
        let mut index = Index::default();
        index.extend([
            entry(1, "a", "start"),
            entry(2, "b", "details"),
            entry(3, "c", "begin"),
            call(4, "d", false),
        ]);
        assert_eq!(index.changeable_from(), Some(4));
        assert_eq!(index.read_after(), Some(3));

        index.truncate(4);
        assert_eq!(index.cursor().unwrap().ordinal, 3);
        assert_eq!(index.changeable_from(), None);
        assert_eq!(index.read_after(), Some(2));
    }

    #[test]
    fn an_index_ends_at_an_earlier_message_only_if_it_holds_exactly_that_one() {
        let mut index = Index::default();
        index.extend((1..=5).map(|n| entry(n, &format!("m{n}"), "x")));
        let cursor = |entry: &Entry| Cursor::new(entry.ordinal, &*entry.mid, entry.digest.clone());
        let three = cursor(&index.entries()[2]);
        for other in [
            None,
            Some(cursor(&entry(3, "other", "x"))),
            Some(cursor(&entry(3, "m3", "text now"))),
            Some(cursor(&entry(6, "m6", "x"))),
        ] {
            assert!(!index.cut_back_to(other.as_ref()), "{other:?}");
            assert_eq!(index.entries().len(), 5);
        }
        assert!(index.cut_back_to(Some(&three)));
        assert!(index.ends_at(Some(&three)));
        assert_eq!(index.ordinal_of("m4"), None);
        // The message that was gone for a moment comes back.
        assert_eq!(index.extend([entry(4, "m4", "x")]), Extend::Continued);
    }

    #[test]
    fn a_pruned_index_holds_only_what_follows_its_base() {
        let mut index = Index::default();
        index.extend((1..=5).map(|n| entry(n, &format!("m{n}"), "x")));
        let gone = index.prune_before(4);
        assert_eq!(gone.len(), 3);
        assert_eq!(index.base(), 4);
        assert_eq!(index.entries().len(), 2);
        // Cut messages coming back in a read are skipped; the rest continue.
        assert_eq!(
            index.extend((3..=7).map(|n| entry(n, &format!("m{n}"), "x"))),
            Extend::Continued
        );
        assert_eq!(index.entries().len(), 4);
        assert_eq!(index.read_after(), Some(6));
        assert_eq!(index.extend([entry(4, "other", "x")]), Extend::Diverged);
        index.truncate(1);
        assert!(index.entries().is_empty());
        assert_eq!(Index::starting_at(4).read_after(), Some(3));
        assert_eq!(Index::starting_at(2).read_after(), Some(1));
        assert_eq!(Index::default().read_after(), None);
    }

    /// The contract's own pair: one stored entry served numbered, then
    /// marked `numbers_unknown` with its tag gone and a new digest.
    fn transition() -> (Entry, Entry) {
        let raw: serde_json::Value = serde_json::from_str(include_str!(
            "../../mc-module/testdata/compaction-0.4.5-numbers-unknown/numbers-unknown-transition.json"
        ))
        .unwrap();
        (
            serde_json::from_value(raw["numbered"].clone()).unwrap(),
            serde_json::from_value(raw["marked"].clone()).unwrap(),
        )
    }

    #[test]
    fn a_marked_entry_is_the_entry_already_held_not_an_edit() {
        let (numbered, served) = transition();
        let mut index = Index::default();
        // The held copy carries a token count the runner reported. A read
        // without a token family can't carry that count again, so the marked
        // form must keep the held one.
        let mut counted = numbered.clone();
        counted.parts[0].tokens = Some(cortexkit_role_compaction::tokens::PartTokens::count(77));
        index.extend_counted(
            [counted, entry(2, "b", "later"), entry(3, "c", "newest")],
            Some("family-a"),
        );
        assert!(index.numbers_unknown_through().is_none());
        index.app_changes();
        // An older entry, so only the identity rule can keep it as it was.
        assert_eq!(
            index.extend_counted([served.clone()], None),
            Extend::Continued
        );
        let held = &index.entries()[0];
        assert!(held.numbers_unknown);
        assert_eq!(held.parts[0].tag, None);
        assert_eq!(held.digest, served.digest);
        assert_eq!(crate::tokens::part(&held.parts[0]), 77);
        assert_eq!(index.find_tag(1).map(|(entry, _)| entry.mid.clone()), None);
        assert_eq!(index.numbers_unknown_through().unwrap().mid, "message-a");
        assert_eq!(index.entries()[1].parts[0].tag, Some(2));
        assert_eq!(index.app_changes().1, vec![1]);
        // Served again the same way, it is a plain repeat.
        assert_eq!(index.extend([served.clone()]), Extend::Continued);

        // A marked entry whose part changed is still an edit.
        let mut index = Index::default();
        index.extend([numbered, entry(2, "b", "later")]);
        let mut edited = served;
        edited.parts[0].digest = entry(9, "z", "other").parts[0].digest.clone();
        assert_eq!(index.extend([edited]), Extend::Diverged);
    }

    #[test]
    fn a_closed_copy_of_a_held_message_is_the_same_message() {
        let closed = |ordinal: u64, mid: &str| {
            let mut entry = entry(ordinal, mid, "x");
            entry.role = Role::User;
            entry.parts[0].id = "0".into();
            entry.digest = cortexkit_role_compaction::read::entry_digest(
                entry.role.clone(),
                entry.notice.as_ref(),
                &entry.parts,
            );
            entry
        };
        let held = || {
            let mut index = Index::starting_at(4);
            let mut cut = entry(4, "d", "x");
            cut.role = Role::System;
            index.extend([cut, entry(5, "e", "y"), entry(6, "f", "z")]);
            index
        };
        // Without the runner's word, other part ids are another content.
        assert_eq!(held().extend([closed(4, "d")]), Extend::Diverged);

        let mut index = held();
        index.app_changes();
        index.note_sealed_through(Some(4));
        assert_eq!(index.extend([closed(4, "d")]), Extend::Continued);
        assert_eq!(index.entries()[0], closed(4, "d"));
        assert_eq!(index.app_changes().1, vec![4]);
        assert_eq!(index.cursor().unwrap().mid, "f");
        // Another id there, or a change after the closed messages, is a
        // change of the transcript as before.
        assert_eq!(index.clone().extend([closed(4, "other")]), Extend::Diverged);
        assert_eq!(index.clone().extend([closed(5, "e")]), Extend::Diverged);

        // Taken back into use, the message has its earlier part ids again.
        index.note_sealed_through(None);
        assert_eq!(index.extend([entry(4, "d", "x")]), Extend::Continued);
        assert_eq!(index.entries()[0], entry(4, "d", "x"));
    }

    #[test]
    fn the_newest_marked_entry_follows_reverts_prunes_and_updates() {
        let marked = |ordinal: u64, mid: &str| {
            let mut entry = entry(ordinal, mid, "x");
            entry.numbers_unknown = true;
            entry.parts[0].tag = None;
            entry.digest = cortexkit_role_compaction::read::entry_digest(
                entry.role.clone(),
                entry.notice.as_ref(),
                &entry.parts,
            );
            entry
        };
        let through = |index: &Index| index.numbers_unknown_through().map(|e| e.ordinal);
        let mut index = Index::default();
        index.extend([
            marked(1, "a"),
            marked(2, "b"),
            entry(3, "c", "x"),
            marked(4, "d"),
        ]);
        assert_eq!(through(&index), Some(4));
        // The newest entry may change; written again unmarked, it no longer
        // counts.
        index.extend([entry(4, "d", "x")]);
        assert_eq!(through(&index), Some(2));
        index.truncate(2);
        assert_eq!(through(&index), Some(1));
        index.extend([entry(2, "e", "x"), marked(3, "f")]);
        assert_eq!(through(&index), Some(3));
        index.prune_before(4);
        assert_eq!(through(&index), None);
    }
}
