//! Transcript reads from the runner and the index they keep current.

use super::*;
use crate::reads::EntryReader;
use cortexkit_role_compaction::read::{Entry, ReadPage};

fn named_matches(index: &Index, wanted: &[(u64, String)], pages: &[ReadPage]) -> bool {
    let mut entries: Vec<_> = pages.iter().flat_map(|page| &page.entries).collect();
    entries.sort_unstable_by_key(|entry| entry.ordinal);
    entries.len() == wanted.len()
        && entries.iter().zip(wanted).all(|(entry, (ordinal, mid))| {
            entry.ordinal == *ordinal && entry.mid == *mid && index.can_refresh_held(entry)
        })
}

fn may_change_search(held: &Entry, read: &Entry) -> bool {
    held.digest != read.digest
        || (held.speaks_for.is_none() && read.speaks_for.is_some())
        || (!read.host_parts.is_empty() && held.host_parts != read.host_parts)
        || (crate::neutral::has_verified_host_frames(read)
            && !crate::neutral::verified_host_frames(held)
                .eq(crate::neutral::verified_host_frames(read)))
}

impl Session {
    /// Log a failed call to the runner's compaction ops. A
    /// `compaction_not_permitted` refusal suspends the session (see
    /// `suspended`); any other failure leaves it to the next notice.
    pub(super) fn runner_call_failed(&mut self, what: &str, error: &crate::client::ClientError) {
        tracing::warn!(
            session = %self.key.session,
            operation = %what,
            %error,
            "ck-mc: session: runner operation failed"
        );
        if error.not_permitted() && !self.suspended {
            tracing::warn!(
                session = %self.key.session,
                "ck-mc: session: the runner refused ck-mc as its compaction provider; suspended until its next Setup"
            );
            self.suspended = true;
            self.suspended_reason = error
                .detail
                .as_ref()
                .and_then(|detail| detail["reason"].as_str())
                .map(str::to_owned);
            self.index_ready = false;
        }
    }

    /// Read the mutable tail and check older running calls without paging
    /// through the entries between them and the tail.
    pub(super) async fn sync_from_changeable<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: &Cursor,
        sealed: Option<u64>,
        family: Option<&str>,
    ) -> bool {
        let tail = self.index.newest_assistant().or_else(|| {
            self.index
                .cursor()
                .filter(|held| held != newest || self.index.running_entries().next().is_some())
                .map(|held| held.ordinal)
        });
        let limit = self.limits.named_limit();
        let running: Vec<_> = self
            .index
            .running_entries()
            .take_while(|entry| tail.is_none_or(|tail| entry.ordinal < tail))
            .take(limit.saturating_add(1))
            .map(|entry| (entry.ordinal, entry.mid.clone()))
            .collect();
        let mut from = tail;
        let mut pages = Vec::new();
        if running.len() > limit {
            from = running.first().map(|(ordinal, _)| *ordinal);
        } else if let Some((oldest, _)) = running.first() {
            let mids = running.iter().map(|(_, mid)| mid.clone()).collect();
            let reader = if self.reads_inside(oldest.checked_sub(1)) {
                self.read_wait.inside_reader(client)
            } else {
                self.read_wait.reader(client)
            };
            let read = crate::reads::named_detail_pages(
                &reader,
                &self.key,
                mids,
                self.limits,
                Detail::Compact,
                |mids| Select::Mids { mids },
            )
            .await;
            if !reader.skipped() {
                self.count_read(
                    read.as_ref()
                        .ok()
                        .map(|pages| pages.iter().map(|page| page.entries.len()).sum()),
                );
            }
            match read {
                Ok(read) if named_matches(&self.index, &running, &read) => pages = read,
                // A missing or replaced entry is not a result arriving on an
                // old call. Read from the oldest selected entry so the range
                // can also account for changes to any other selected ones.
                Ok(_) => from = Some(*oldest),
                // The runner answered, but knows nothing about a name. Asking
                // for it again with every notice would hold the chat for good.
                Err(error) if error.message == crate::reads::UNANSWERED => from = Some(*oldest),
                Err(error) => {
                    if !reader.wait_logged() && !error.message.starts_with("runner fault:") {
                        self.runner_call_failed("session.entries", &error);
                    }
                    self.retry_named_notice = !self.suspended;
                    return false;
                }
            }
        }

        self.index.note_sealed_through(sealed);
        self.index.extend_counted([], family);
        self.note_search_reconcile(from);
        for page in pages {
            let mut changed = Vec::new();
            for entry in &page.entries {
                if self
                    .index
                    .at(entry.ordinal)
                    .is_some_and(|held| may_change_search(held, entry))
                {
                    changed.push(entry.ordinal);
                    self.note_search_reconcile(Some(entry.ordinal));
                    if lanes::media::in_tool_result(entry) {
                        self.check_media_texts();
                    }
                }
            }
            let result = self
                .index
                .extend_counted(page.entries, page.token_family.as_deref());
            debug_assert_eq!(result, Extend::Continued);
            if self.db.is_some() {
                for entry in changed
                    .into_iter()
                    .filter_map(|ordinal| self.index.at(ordinal))
                {
                    self.named_search_changes.retain(|old| old.mid != entry.mid);
                    self.named_search_changes.push(entry.clone());
                }
            }
        }
        let Some(from) = from else { return true };
        let after = from.checked_sub(1).filter(|after| *after > 0);
        self.read_until_from(client, Some(newest), true, after)
            .await
    }

    pub(super) fn note_search_reconcile(&mut self, from: Option<u64>) {
        self.search_reconcile_from = self.search_reconcile_from.into_iter().chain(from).min();
    }

    pub(super) async fn sync<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: Option<&Cursor>,
    ) -> bool {
        let force = !self.index_ready
            || self
                .cut
                .is_some_and(|cut| newest.map_or(0, |cursor| cursor.ordinal) < cut);
        self.read_until(client, newest, force).await
    }

    /// Read until the index ends at `newest`; with `force`, read at least
    /// once.
    pub(super) async fn read_until<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: Option<&Cursor>,
        force: bool,
    ) -> bool {
        self.read_until_from(client, newest, force, self.index.read_after())
            .await
    }

    /// Count one transcript read ck-mc made to the runner and the entries it
    /// returned (`None` when it failed), for Setup's closing log line. A
    /// read of messages by id that the `reads` helpers split into several
    /// requests counts once.
    pub(super) fn count_read(&self, entries: Option<usize>) {
        self.refused_reads.note(entries.is_some());
        self.runner_reads.reads.fetch_add(1, Ordering::Relaxed);
        if let Some(entries) = entries {
            self.runner_reads
                .entries
                .fetch_add(entries as u64, Ordering::Relaxed);
        }
    }

    /// Whether a read of the entries after `after` asks only for entries
    /// after the cut message. A runner can refuse reads that reach the cut
    /// message or the history before it while it still serves the rest, so
    /// those reads wait apart from these after a refusal. Without a cut every
    /// read waits with the others.
    pub(super) fn reads_inside(&self, after: Option<u64>) -> bool {
        self.cut
            .is_some_and(|cut| after.is_some_and(|after| after >= cut))
    }

    pub(super) async fn read_until_from<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: Option<&Cursor>,
        force: bool,
        after: Option<u64>,
    ) -> bool {
        self.read_pages(client, newest, force, after, false).await
    }

    pub(super) async fn refresh_at_setup<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: Option<&Cursor>,
        force: bool,
        after: Option<u64>,
    ) -> bool {
        self.read_pages(client, newest, force, after, true).await
    }

    async fn read_pages<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: Option<&Cursor>,
        force: bool,
        mut after: Option<u64>,
        at_setup: bool,
    ) -> bool {
        let mut rebuilt = false;
        let mut setup_end = None;
        loop {
            // A matching old tip says nothing about entries on pages that a
            // forced refresh has not read yet.
            if !force && !rebuilt && self.index.ends_at(newest) {
                return true;
            }
            let request = self.limits.after(after, None, Detail::Compact);
            let reader = if self.reads_inside(after) {
                self.read_wait.inside_reader(client)
            } else {
                self.read_wait.reader(client)
            };
            let page = reader.read_entries(&self.key, request).await;
            if !reader.skipped() {
                self.count_read(page.as_ref().ok().map(|page| page.entries.len()));
            }
            let mut page = match page {
                Ok(page) => page,
                Err(error) => {
                    if !reader.wait_logged() {
                        self.runner_call_failed("session.entries", &error);
                    }
                    // A refused read of the cut message may be stood in for
                    // from inside the runner's window: the index then holds
                    // it by its anchor and is read from the message after it.
                    if !self.suspended
                        && self
                            .anchor_after_refused_cut_read(client, after, &error)
                            .await
                    {
                        after = self.index.read_after();
                        continue;
                    }
                    return false;
                }
            };
            let runner_newest = page.head.newest.as_ref().map_or(0, |cursor| cursor.ordinal);
            if crate::reads::check_page(&self.key, after, &page).is_err()
                || page
                    .next_after
                    .is_some_and(|next| next <= after.unwrap_or(0))
            {
                return false;
            }
            // Another message where the cut message is, or a transcript that
            // ends before it, ends the stand-in for it.
            self.note_cut_evidence(&page.entries, page.head.newest.as_ref());
            if self.cut.is_some_and(|cut| runner_newest < cut) {
                if rebuilt {
                    tracing::info!(
                        session = %self.key.session,
                        newest = ?page.head.newest,
                        cut = ?self.cut,
                        "ck-mc: session: transcript keeps changing under a read; the runner's newest entry is before the cut"
                    );
                    return false;
                }
                // The transcript ends before the cut, and no revert was
                // reported: the inference is that a revert removed every
                // message after the runner's newest entry. It may forget the
                // summaries that end after that entry only within the bound
                // Setup's check keeps (see `IMPLICIT_FORGET_LIMIT`); past it
                // the session is held instead, and the next notice's check
                // decides whether a restore explains the loss. No read is
                // needed to count them.
                let past = self
                    .summaries
                    .iter()
                    .filter(|summary| summary.end_message as u64 > runner_newest)
                    .count();
                if past > IMPLICIT_FORGET_LIMIT {
                    self.hold_transcript_behind(past, page.head.newest.as_ref());
                    return false;
                }
                self.invalidate_transcript_from(runner_newest + 1);
                self.restart_index(&mut rebuilt, &mut after);
                continue;
            }
            if at_setup {
                // Setup reads through the newest entry named by the first
                // page. Appends during the read come in on notices instead.
                let end = *setup_end.get_or_insert(runner_newest);
                if runner_newest > end {
                    if let Ok(last) = page
                        .entries
                        .binary_search_by_key(&end, |entry| entry.ordinal)
                    {
                        page.entries.truncate(last + 1);
                        let entry = &page.entries[last];
                        page.head.newest = Some(Cursor::new(
                            entry.ordinal,
                            entry.mid.clone(),
                            entry.digest.clone(),
                        ));
                        page.next_after = None;
                    }
                }
            }
            // Which ordinals this page carried, for the give-up log below.
            let page_span = (
                page.entries.first().map(|entry| entry.ordinal),
                page.entries.last().map(|entry| entry.ordinal),
            );
            let read_from = after;
            match self
                .index
                .extend_counted(page.entries, page.token_family.as_deref())
            {
                Extend::Continued => match page.next_after {
                    Some(next) => after = Some(next),
                    None => {
                        if !self.index.ends_at(page.head.newest.as_ref()) {
                            // Claude Code writes an answer to its file a
                            // moment after its runner has reported it, so the
                            // newest message can be gone for one notice. That
                            // must not cost a read of everything since the cut.
                            if self.index.cut_back_to(page.head.newest.as_ref()) {
                                return true;
                            }
                            if !rebuilt {
                                self.restart_index(&mut rebuilt, &mut after);
                                continue;
                            }
                            tracing::info!(
                                session = %self.key.session,
                                last_entry = ?self.index.cursor(),
                                newest = ?page.head.newest,
                                "ck-mc: session: transcript keeps changing under a read; the last page ends at a different entry than its head reports"
                            );
                            return false;
                        }
                        return true;
                    }
                },
                Extend::Gap | Extend::Diverged if !rebuilt => {
                    self.restart_index(&mut rebuilt, &mut after)
                }
                outcome @ (Extend::Gap | Extend::Diverged) => {
                    tracing::info!(
                        session = %self.key.session,
                        ?outcome,
                        ?read_from,
                        first_ordinal = ?page_span.0,
                        last_ordinal = ?page_span.1,
                        last_entry = ?self.index.cursor(),
                        "ck-mc: session: transcript keeps changing under a read"
                    );
                    return false;
                }
            }
        }
    }

    /// Read the index again from the cut, the oldest message the model still
    /// sees.
    fn restart_index(&mut self, rebuilt: &mut bool, after: &mut Option<u64>) {
        self.index = Index::starting_at(self.cut.unwrap_or(1));
        *rebuilt = true;
        *after = self.index.read_after();
    }

    /// Record work for the independent search indexer. Its durable watermark
    /// handles ordinary catch-up, including sessions moved from the standalone
    /// plugin with an unfinished search index. The earliest replacement ordinal
    /// invalidates rows from an undone branch before the reader continues.
    pub(crate) fn search_mark(&mut self) -> crate::search::background::Mark {
        crate::search::background::Mark {
            limits: self.limits,
            read_wait: self.read_wait.handle(),
            newest: self.index.cursor(),
            from: self.search_dirty_from.take(),
            reconcile: self.search_reconcile_from.take(),
            named_changes: std::mem::take(&mut self.named_search_changes),
            base: self.index.base(),
            entries: self.index.snapshot(),
            is_subagent: if self.management == crate::management::Management::HeadOnly {
                self.preset != crate::catalog::Preset::Head
            } else {
                !self.features.summarizer
            },
        }
    }

    pub(crate) fn search_enabled(&self) -> bool {
        // Tools can also be served to plugin hosts; only runner compaction
        // sessions may refresh the plugin's shared last-response metadata.
        self.management != crate::management::Management::Nothing
            && self.compacting()
            && !self.preset.clean_slate()
            && !self.suspended
            && self.index_ready
    }

    pub(super) fn forget_missing(&mut self) {
        self.forget_omitted();
        let index = &self.index;
        let mut removed = Vec::new();
        self.queued.retain(|key| {
            let keep = index.find(&key.0, &key.1).is_some();
            if !keep {
                removed.push(key.clone());
            }
            keep
        });
        self.image_outputs
            .retain(|(mid, part), _| index.find(mid, part).is_some());
        self.caveman.retain_present(index);
        self.app_prune_stamps(removed);
    }

    pub(super) fn forget_omitted(&mut self) {
        fn prune_keep(
            kept: &mut Option<BTreeSet<lanes::PartKey>>,
            carried: impl Fn(&lanes::PartKey) -> bool,
        ) -> bool {
            let Some(parts) = kept.as_mut().filter(|parts| !parts.is_empty()) else {
                return false;
            };
            parts.retain(carried);
            if parts.is_empty() {
                *kept = None;
                return true;
            }
            false
        }

        let index = &self.index;
        let still_eligible = |(mid, part): &lanes::PartKey| {
            index
                .find(mid, part)
                .is_none_or(|(_, part)| crate::neutral::carries_part(part))
        };
        self.queued.retain(still_eligible);
        self.refused_once.retain(still_eligible);
        self.image_outputs.retain(|key, _| still_eligible(key));
        if prune_keep(&mut self.pending_keep, still_eligible) {
            self.pending_keep_after = None;
        }
        // A refusal may restore waiting drops and keeps from an earlier
        // offer. Forget these parts in the rollback copies as well.
        for pending in &mut self.unconfirmed {
            pending.covered.retain(still_eligible);
            pending.cut_covered.retain(still_eligible);
            pending.before.queued.retain(still_eligible);
            pending.before.refused_once.retain(still_eligible);
            if prune_keep(&mut pending.before.pending_keep, still_eligible) {
                pending.before.pending_keep_after = None;
            }
        }
        self.app.stamps.retain(|key, _| {
            let keep = still_eligible(key);
            if !keep {
                self.app_projection.dirty.insert(key.0.clone());
            }
            keep
        });
    }

    /// Note that the media the model sees may have come nearer a limit.
    pub(super) fn check_media_texts(&mut self) {
        if self.media_texts == MediaTexts::Settled {
            self.media_texts = MediaTexts::CheckLimits;
        }
    }

    /// Once the media the model sees come near a limit of the provider, read
    /// what a view needs to remove them. When a request holds too many, the
    /// runner asks for such a view by a ride, which must be answered at once
    /// and can't read. A chat may never rebuild before that ride: its usage
    /// is low, or a rebuild would cost the model the thinking of its current
    /// turn, which some providers sign and accept back only unchanged
    /// ([`Session::signed_thinking_held`]). An unanswered ride is expensive:
    /// the runner then leaves out only as many of the oldest images as it
    /// must, and with each new image one more, and each time the provider
    /// writes everything after them into its cache again.
    pub(super) async fn read_ahead_for_media<C: RunnerClient>(&mut self, client: &C) {
        if !self.index_ready {
            return;
        }
        let due = match std::mem::take(&mut self.media_texts) {
            MediaTexts::Settled => false,
            MediaTexts::CheckLimits => self.media_nears_limit(),
            MediaTexts::Read => true,
        };
        if due {
            self.read_attachment_texts(client, true).await;
        }
    }

    fn media_nears_limit(&self) -> bool {
        let Some(limits) = self.conditions.rules.media.as_ref() else {
            return false;
        };
        let served = self.rendered_view(self.latest.as_ref());
        lanes::media::nears_limit(
            &self.index,
            limits,
            served
                .iter()
                .flat_map(|view| &view.edits)
                .map(|edit| &edit.op),
        )
    }

    /// Read in full the tool results with attachments a media lane may strip
    /// and whose original output ck-mc has not read yet, then build.
    /// Only Setup and a notice read, since they may wait on the runner; a ride
    /// must answer before the runner's request, so it builds with what it
    /// has ([`Session::read_ahead_for_media`]).
    pub(super) async fn build_now<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
    ) -> (Option<View>, u64) {
        // `build` makes no view from an index that is not ready (a held
        // session's included), so nothing is read for one.
        if !self.index_ready {
            return (None, 0);
        }
        self.read_texts_for_build(client).await;
        self.build(settings, None, false, None)
    }

    /// The reads of [`Session::build_now`], for a caller that builds with
    /// other permissions.
    pub(super) async fn read_texts_for_build<C: RunnerClient>(&mut self, client: &C) {
        let limited = lanes::media::has_limits(self.conditions.rules.media.as_ref());
        self.read_attachment_texts(client, limited).await;
    }

    /// `documents`: also the results that carry documents and those that
    /// failed, which only the media-limit lane removes.
    async fn read_attachment_texts<C: RunnerClient>(&mut self, client: &C, documents: bool) {
        let edited = self.edited(None);
        let results = if documents {
            lanes::attachment_results(&self.index, &edited, true)
        } else {
            lanes::image_results(&self.index, &edited)
        };
        let wanted: Vec<lanes::PartKey> = results
            .into_iter()
            .filter(|key| !self.image_outputs.contains_key(key))
            .collect();
        if !wanted.is_empty() {
            let mids: Vec<String> = wanted
                .iter()
                .map(|(mid, _)| mid.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let reader = self.read_wait.reader(client);
            let read = crate::reads::named(&reader, &self.key, mids, self.limits, |mids| {
                Select::Mids { mids }
            })
            .await;
            if !reader.skipped() {
                self.count_read(read.as_ref().ok().map(Vec::len));
            }
            match read {
                Ok(entries) => {
                    for entry in entries {
                        for part in entry.parts {
                            let key = (entry.mid.clone(), part.id.clone());
                            // Only text read from the part the index holds.
                            let same = self
                                .index
                                .find(&key.0, &key.1)
                                .is_some_and(|(_, held)| held.digest == part.digest);
                            if let (PartBody::Tool(tool), true, true) =
                                (part.body, same, wanted.contains(&key))
                            {
                                if let Some(output) = tool.output {
                                    self.image_outputs.insert(key, output);
                                }
                            }
                        }
                    }
                }
                // The reader already logged a runner fault once for this read.
                Err(error)
                    if reader.wait_logged() || error.message.starts_with("runner fault:") => {}
                Err(error) => tracing::warn!(
                    session = %self.key.session,
                    ?error,
                    "ck-mc: session: reading tool results with images failed"
                ),
            }
        }
    }
}
