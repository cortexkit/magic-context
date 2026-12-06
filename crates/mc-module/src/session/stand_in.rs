//! Answering the summary check from inside the runner's window when the
//! runner refuses to read the history before it.
//!
//! After a restart the module checks that the transcript still holds its
//! summaries, and it reads its index from the cut message (the last message
//! the applied view removes). Both reads can reach the history before the
//! window the runner serves, and a runner can refuse those while it still
//! serves the window. Then nothing would be checked or read, no view would
//! be built, and the chat would grow with nothing trimming it.
//!
//! The witness saved with the session state names the cut message and the
//! first message after it, as the index held them when the summaries agreed
//! with the transcript. When a read of the cut message is refused, the
//! module reads the one message at the witness's ordinal, inside the window.
//! The same id there stands in for the check. A runner that removes a
//! suffix of the history removes or replaces that message too, so the
//! message after the cut being the same one rules out every such change
//! that reaches the cut message. It is weaker than the real check by one
//! position: a runner that rewrote only the cut message in place, keeping
//! the message after it, passes it. So the index then holds the cut message
//! by its anchor ([`crate::index::CutAnchor`]) and is read from the message
//! after it, and the real read is owed and tried again later. Once the
//! runner shows anything else where the cut message is, no stand-in speaks
//! for that cut message again in the process ([`Session::end_stand_in`]).

use super::*;
use crate::reads::EntryReader;
use std::time::Duration;

/// How long the module waits before reading the cut message again when the
/// runner's refusal gives no time of its own, and the longest a runner's
/// time can make it wait.
const CUT_READ_WAIT: Duration = Duration::from_secs(10 * 60);

/// The cut message and the first message after it, as the index held them
/// while the summaries agreed with the transcript. Saved with the session
/// state: written only from a ready index that holds the real cut message
/// with the id of the summary that ends there, and the message after it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SummaryWitness {
    pub cut_ordinal: u64,
    pub cut_mid: String,
    pub next_ordinal: u64,
    pub next_mid: String,
}

/// What this process still owes the summary check. In memory only: a
/// restart checks again.
#[derive(Clone, Debug, Default)]
pub(super) struct Owed {
    /// The check made with no reported revert did not answer in this
    /// process: no view is built until it answers, unless the stand-in
    /// passed.
    pub(super) check_unanswered: bool,
    /// When the cut message may be read again while its anchor stands.
    pub(super) retry_at: Option<tokio::time::Instant>,
    /// The stand-in was logged for this process.
    pub(super) logged: bool,
    /// A stand-in passed and the real check has not answered since.
    pub(super) answer_pending: bool,
    /// The real check answering after a stand-in was logged for this process.
    pub(super) answer_logged: bool,
    /// A witness the runner's transcript already contradicted, so its read is
    /// not repeated.
    pub(super) refuted: Option<SummaryWitness>,
    /// The cut message the runner contradicted in this process. While the
    /// summaries still end there, no stand-in runs for it and no witness is
    /// written for it.
    pub(super) ended: Option<Ended>,
}

/// A cut message (the end of a summary, by ordinal and id) the runner showed
/// to be something else: another id at its ordinal, or a transcript that
/// ends before it. It stops counting when that summary is forgotten, or
/// once a check the runner answered after it is followed by an index read
/// from the cut that holds the cut message itself again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Ended {
    pub(super) cut_ordinal: u64,
    pub(super) cut_mid: String,
    /// The runner answered a summary check since the contradiction.
    pub(super) checked: bool,
}

/// How long to wait before reading the cut message again after `refusal`:
/// the runner's retry time when it gave one, at most [`CUT_READ_WAIT`].
fn wait_after(refusal: &crate::client::ClientError) -> Duration {
    refusal
        .detail
        .as_ref()
        .and_then(|detail| detail.get("retry_after_ms"))
        .and_then(serde_json::Value::as_u64)
        .map_or(CUT_READ_WAIT, |ms| {
            Duration::from_millis(ms).min(CUT_READ_WAIT)
        })
}

impl Session {
    /// The cut ordinal and the id of the summary that ends there: the cut
    /// message as the summaries name it. None without a cut, a summary that
    /// ends at it, or that summary's end id (older rows lack it).
    pub(super) fn cut_message(&self) -> Option<(u64, &str)> {
        let cut = self.cut?;
        let summary = self
            .summaries
            .iter()
            .rev()
            .find(|summary| summary.end_message as u64 == cut)?;
        (!summary.end_message_id.is_empty()).then_some((cut, summary.end_message_id.as_str()))
    }

    /// The saved witness, when it belongs to the cut message the summaries
    /// name now. A witness written for another cut message proves nothing
    /// about this one. (A session whose transcript the runner showed to be
    /// behind its summaries never gets here: it reads nothing until the
    /// runner answers a summary check.)
    fn usable_witness(&self) -> Option<&SummaryWitness> {
        let (cut, mid) = self.cut_message()?;
        self.witness.as_ref().filter(|witness| {
            witness.cut_ordinal == cut && witness.cut_mid == mid && witness.next_ordinal == cut + 1
        })
    }

    /// Whether the runner contradicted, in this process, the cut message the
    /// summaries name now. A contradiction of a summary since forgotten no
    /// longer counts and is dropped.
    fn cut_message_contradicted(&mut self) -> bool {
        let Some(ended) = &self.owed.ended else {
            return false;
        };
        let held = self.summaries.iter().any(|summary| {
            summary.end_message as u64 == ended.cut_ordinal
                && summary.end_message_id == ended.cut_mid
        });
        if !held {
            self.owed.ended = None;
            return false;
        }
        self.cut_message()
            .is_some_and(|(cut, mid)| cut == ended.cut_ordinal && mid == ended.cut_mid)
    }

    /// Bring the saved witness up to date from the index. It is written only
    /// from a ready index of a session that is not held, holding the real cut
    /// message with the summary's id and the message after it; it is cleared
    /// when such an index holds no message after the cut message. Otherwise
    /// it stays as it was, so it only ever describes a transcript the
    /// summaries agreed with. The anchor is not an entry, so an index whose
    /// cut message only the anchor holds writes nothing; nor does a cut
    /// message the runner contradicted in this process.
    pub(crate) fn refresh_witness(&mut self) {
        if !self.index_ready || self.transcript_behind.is_some() || self.cut_message_contradicted()
        {
            return;
        }
        let Some((cut, mid)) = self.cut_message() else {
            return;
        };
        let entries = self.index.entries();
        if !entries
            .first()
            .is_some_and(|first| first.ordinal == cut && first.mid == mid)
        {
            return;
        }
        let witness = entries.get(1).map(|next| SummaryWitness {
            cut_ordinal: cut,
            cut_mid: mid.to_owned(),
            next_ordinal: next.ordinal,
            next_mid: next.mid.clone(),
        });
        self.witness = witness;
    }

    /// The runner refused a read of the cut message (`refusal`). Read the
    /// message at the witness's ordinal, inside the window, and say whether
    /// it is the one saved. No witness, a read refused or answered without
    /// an entry there, or another message there: false, and nothing changes.
    /// Nor does it run for a cut message the runner contradicted in this
    /// process: a refusal never brings back what an answer showed wrong.
    pub(super) async fn stand_in<C: RunnerClient>(
        &mut self,
        client: &C,
        refusal: &crate::client::ClientError,
    ) -> bool {
        if self.cut_message_contradicted() {
            return false;
        }
        let Some(witness) = self.usable_witness().cloned() else {
            return false;
        };
        if self.owed.refuted.as_ref() == Some(&witness) {
            return false;
        }
        let request = self
            .limits
            .after(Some(witness.cut_ordinal), Some(1), Detail::Compact);
        let reader = self.read_wait.inside_reader(client);
        let page = reader.read_entries(&self.key, request).await;
        if !reader.skipped() {
            self.count_read(page.as_ref().ok().map(|page| page.entries.len()));
        }
        let Ok(page) = page else {
            return false;
        };
        let same = page.entries.first().is_some_and(|entry| {
            entry.ordinal == witness.next_ordinal && entry.mid == witness.next_mid
        });
        if !same {
            self.owed.refuted = Some(witness);
            return false;
        }
        self.owed.retry_at = Some(tokio::time::Instant::now() + wait_after(refusal));
        self.owed.answer_pending = true;
        if !std::mem::replace(&mut self.owed.logged, true) {
            tracing::warn!(
                session = %self.key.session,
                cut_ordinal = witness.cut_ordinal,
                cut_mid = %witness.cut_mid,
                next_ordinal = witness.next_ordinal,
                code = %refusal.code.as_deref().unwrap_or("none"),
                "ck-mc: session: summary check stood in: the runner refused to read the cut message, and the message after it is still the one saved; the index is read from there, and the cut message is read again later"
            );
        }
        true
    }

    /// Hold the cut message by its anchor, after a stand-in passed, so the
    /// index is read from the message after it. An index that already holds
    /// the real cut message keeps it.
    pub(super) fn anchor_cut_message(&mut self) {
        let Some((cut, mid)) = self.cut_message() else {
            return;
        };
        if self
            .index
            .entries()
            .first()
            .is_some_and(|first| first.ordinal == cut && first.mid == mid)
        {
            return;
        }
        self.index = Index::anchored(cut, mid.to_owned());
    }

    /// A read of the index from the cut message (after `after`) was refused
    /// with `refusal`. When the stand-in passes, the index holds the cut
    /// message by its anchor, and the read goes on from the message after
    /// it. Only an empty index that starts at the cut message, of a session
    /// that is not held, qualifies.
    pub(super) async fn anchor_after_refused_cut_read<C: RunnerClient>(
        &mut self,
        client: &C,
        after: Option<u64>,
        refusal: &crate::client::ClientError,
    ) -> bool {
        let Some(cut) = self.cut else {
            return false;
        };
        let reads_cut = after == cut.checked_sub(1).filter(|after| *after > 0);
        if !reads_cut
            || self.index.start() != cut
            || self.index.cut_anchor().is_some()
            || !self.index.entries().is_empty()
            || !self.stand_in(client, refusal).await
        {
            return false;
        }
        self.anchor_cut_message();
        self.index.cut_anchor().is_some()
    }

    /// Take what the runner showed (`entries`, and `newest`, its newest
    /// entry) as evidence against the cut message: another id at its
    /// ordinal, or a transcript that ends before it, ends the stand-in for it
    /// ([`Session::end_stand_in`]).
    pub(super) fn note_cut_evidence(
        &mut self,
        entries: &[cortexkit_role_compaction::read::Entry],
        newest: Option<&Cursor>,
    ) {
        let Some((cut, mid)) = self.cut_message() else {
            return;
        };
        let contradicted = newest.is_none_or(|newest| newest.ordinal < cut)
            || entries
                .iter()
                .any(|entry| entry.ordinal == cut && entry.mid != mid);
        if contradicted {
            self.end_stand_in();
        }
    }

    /// The runner showed something other than the cut message where it was.
    /// A stand-in speaks for the cut message only while the runner has never
    /// shown anything else there, so for as long as the summaries end at it
    /// in this process no stand-in runs for it, its witness is refuted and
    /// the saved one is cleared with the next save. An anchor holding it goes
    /// now, before any check runs: the index is empty from the cut and not
    /// ready, and the check is owed, so no view is built until the runner
    /// answers the check and the index is read again from the cut it leaves.
    pub(super) fn end_stand_in(&mut self) {
        let Some((cut, mid)) = self
            .cut_message()
            .map(|(cut, mid)| (cut, mid.to_owned()))
            .or_else(|| {
                self.index
                    .cut_anchor()
                    .map(|anchor| (anchor.ordinal, anchor.mid.clone()))
            })
        else {
            return;
        };
        if let Some(witness) = self.usable_witness().cloned() {
            self.owed.refuted = Some(witness);
        }
        if self
            .witness
            .as_ref()
            .is_some_and(|witness| witness.cut_ordinal == cut && witness.cut_mid == mid)
        {
            self.witness = None;
        }
        let first = self
            .owed
            .ended
            .as_ref()
            .is_none_or(|ended| ended.cut_ordinal != cut || ended.cut_mid != mid);
        self.owed.ended = Some(Ended {
            cut_ordinal: cut,
            cut_mid: mid.clone(),
            checked: false,
        });
        let anchored = self.index.cut_anchor().is_some();
        if anchored {
            self.owed.check_unanswered = true;
            self.owed.retry_at = None;
            // What the apps show after the cut message may belong to another
            // history, as after any divergence there.
            self.app_projection.revert(cut);
            self.index = Index::starting_at(cut);
            self.index_ready = false;
        }
        if first {
            tracing::warn!(
                session = %self.key.session,
                cut_ordinal = cut,
                cut_mid = %mid,
                anchored,
                "ck-mc: session: summary check not stood in again: the runner shows another message, or none, where the cut message is; only a check the runner answers decides it"
            );
        }
    }

    /// A summary check the runner answered: a contradiction of the cut
    /// message stops counting once an index read from the cut holds the cut
    /// message itself again ([`Session::clear_cut_contradiction`]).
    pub(super) fn note_check_answered(&mut self) {
        if let Some(ended) = &mut self.owed.ended {
            ended.checked = true;
        }
    }

    /// After a read made the index ready: a cut message the runner
    /// contradicted, then answered a check for, and now shows again as the
    /// first entry of an index read from the cut, is no longer contradicted.
    pub(super) fn clear_cut_contradiction(&mut self) {
        let Some(ended) = &self.owed.ended else {
            return;
        };
        if ended.checked
            && self.index_ready
            && self.index.entries().first().is_some_and(|first| {
                first.ordinal == ended.cut_ordinal && first.mid == ended.cut_mid
            })
        {
            self.owed.ended = None;
        }
    }

    /// While the cut message is held by its anchor, a notice or ride after
    /// the wait reads it again. The same message takes the anchor's place,
    /// which also answers an owed check whose summary ends there. Another
    /// message there, or none, ends the stand-in and runs the check by id as
    /// at Setup. A refusal waits again.
    pub(super) async fn read_cut_message_again<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: Option<&Cursor>,
    ) {
        let Some(anchor) = self.index.cut_anchor().cloned() else {
            return;
        };
        let now = tokio::time::Instant::now();
        if self.owed.retry_at.is_some_and(|at| now < at) {
            return;
        }
        let after = anchor.ordinal.checked_sub(1).filter(|after| *after > 0);
        let request = self.limits.after(after, Some(1), Detail::Compact);
        let reader = self.read_wait.reader(client);
        let page = reader.read_entries(&self.key, request).await;
        if !reader.skipped() {
            self.count_read(page.as_ref().ok().map(|page| page.entries.len()));
        }
        let page = match page {
            Ok(page) => page,
            Err(error) => {
                self.owed.retry_at = Some(now + wait_after(&error));
                return;
            }
        };
        let family = page.token_family.clone();
        let cut = page
            .entries
            .into_iter()
            .next()
            .filter(|entry| entry.ordinal == anchor.ordinal);
        match cut {
            Some(entry) if entry.mid == anchor.mid => {
                self.index.extend_counted(vec![entry], family.as_deref());
                self.owed.retry_at = None;
                if self.owed.check_unanswered {
                    self.settle_owed_check(client, newest).await;
                } else {
                    self.log_check_answered();
                }
            }
            _ => {
                self.end_stand_in();
                self.run_owed_check(client, newest).await;
            }
        }
    }

    /// An owed check is answered by any read that returned the message its
    /// newest summary ends on: the same id there answers it whole. Another
    /// id, or an index that ends before it, runs the check by id, the one a
    /// session runs when the runner sets it up.
    /// A summary that ends at the cut message held by its anchor leaves the
    /// check owed, since the stand-in passed for it.
    pub(super) async fn settle_owed_check<C: RunnerClient>(
        &mut self,
        client: &C,
        newest: Option<&Cursor>,
    ) {
        if !self.owed.check_unanswered || !self.index_ready {
            return;
        }
        let Some((end, end_mid)) = self
            .summaries
            .last()
            .map(|summary| (summary.end_message as u64, summary.end_message_id.clone()))
        else {
            self.check_answered();
            return;
        };
        // The check by id stops at a summary without that id: nothing to
        // compare, as the check itself would find.
        if end_mid.is_empty() {
            self.check_answered();
            return;
        }
        match self.index.at(end) {
            Some(entry) if entry.mid == end_mid => {
                self.check_answered();
                return;
            }
            Some(_) => {}
            None if self
                .index
                .cut_anchor()
                .is_some_and(|anchor| anchor.ordinal == end && anchor.mid == end_mid) =>
            {
                return;
            }
            None => {}
        }
        self.run_owed_check(client, newest).await;
    }

    /// The check by id (the one a session runs when the runner sets it up),
    /// for a session that owes it: behind
    /// holds the session; whole forgets what it says and reads the index
    /// again from the cut (also when the runner contradicted the cut
    /// message: the index read before the check may hold that other
    /// history); a refused read leaves it owed and the index not ready.
    async fn run_owed_check<C: RunnerClient>(&mut self, client: &C, newest: Option<&Cursor>) {
        match self.check_summaries(client).await {
            SummaryCheck::Behind { failed } => {
                self.hold_transcript_behind(failed, newest);
            }
            SummaryCheck::Whole { forget_from } => {
                self.release_transcript_hold();
                self.check_answered();
                if let Some(ordinal) = forget_from {
                    self.invalidate_transcript_from(ordinal);
                }
                if forget_from.is_some()
                    || self.index.cut_anchor().is_some()
                    || self.cut_message_contradicted()
                {
                    self.index = Index::starting_at(self.cut.unwrap_or(1));
                    self.index_ready = self.read_until(client, newest, true).await;
                }
            }
            SummaryCheck::ReadFailed { .. } => {
                self.owed.check_unanswered = true;
                self.index_ready = false;
            }
        }
    }

    /// The owed check answered. Logged once a stand-in had passed and the
    /// cut message is no longer held by its anchor.
    fn check_answered(&mut self) {
        self.owed.check_unanswered = false;
        self.note_check_answered();
        if self.index.cut_anchor().is_none() {
            self.log_check_answered();
        }
    }

    /// A ready index that starts at the cut holds the cut message either as
    /// its first entry or by its anchor, never both and never neither.
    pub(super) fn debug_assert_cut_held(&self) {
        let Some(cut) = self
            .cut
            .filter(|cut| self.index_ready && self.index.start() == *cut)
        else {
            return;
        };
        let real = self
            .index
            .entries()
            .first()
            .is_some_and(|first| first.ordinal == cut);
        debug_assert!(
            real != self.index.cut_anchor().is_some(),
            "a ready index must hold the cut message {cut} as its first entry or by its anchor, not both or neither"
        );
    }

    fn log_check_answered(&mut self) {
        if std::mem::take(&mut self.owed.answer_pending)
            && !std::mem::replace(&mut self.owed.answer_logged, true)
        {
            tracing::info!(
                session = %self.key.session,
                cut_ordinal = ?self.cut,
                "ck-mc: session: summary check answered by the runner after it was stood in"
            );
        }
    }
}
