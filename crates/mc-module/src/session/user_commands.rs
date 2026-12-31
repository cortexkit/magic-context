use super::wrapup_cold::{ends_by_itself, NOT_READY};
use super::*;
use crate::user_commands::Noun;
use cortexkit_role_compaction::part::Part;
use cortexkit_role_compaction::read::Entry;
use cortexkit_role_user_commands::{
    ErrorBody, Fact, FactValue, Figure, ModuleRunRequest, Preview, RunReply,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const ANSWER_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
// A person would have to flush more than ten times an hour to fill this in a
// day. The cap bounds each session document without retiring a live answer.
pub(super) const MAX_ANSWERS: usize = 256;

pub(super) fn wall_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as i64)
}

pub(super) fn outcome_unknown() -> ErrorBody {
    ErrorBody::new(
        "unavailable",
        "The command outcome could not be recorded; retry with the same request_id.",
    )
}

pub(super) fn number(
    label: &str,
    value: u64,
    unit: &str,
    noun: Option<Noun>,
    approx: bool,
) -> Fact {
    let mut data = FactValue::number(value as f64);
    data.unit = Some(unit.into());
    data.noun = noun.map(|noun| noun.for_count(value).to_owned());
    data.approx = approx.then_some(true);
    Fact::new(label, data)
}

/// What a flush removes, in words: nothing that its facts count as 0.
pub(super) fn landing(drops: bool, cleanup: bool) -> Option<&'static str> {
    match (drops, cleanup) {
        (true, true) => Some("queued drops and cleanup"),
        (true, false) => Some("queued drops"),
        (false, true) => Some("cleanup"),
        (false, false) => None,
    }
}

fn flush_effect(summarized: bool, memories: bool, lands: Option<&str>) -> String {
    let and_lands = || lands.map_or_else(String::new, |what| format!(" and lands {what}"));
    if summarized && memories {
        let rest = lands.map_or_else(
            || " and shows the changed memories".into(),
            |what| format!(", shows the changed memories and lands {what}"),
        );
        format!("Replaces the summarized messages with their summaries{rest} in one rebuild")
    } else if summarized {
        format!(
            "Replaces the summarized messages with their summaries{} in one rebuild",
            and_lands()
        )
    } else if memories {
        format!("Shows the changed memories{} in one rebuild", and_lands())
    } else {
        lands.map_or_else(
            // A newer document or profile, for example.
            || "Brings what this chat is shown up to date in one rebuild".into(),
            |what| format!("Lands {what} in one rebuild"),
        )
    }
}

#[cfg(test)]
mod effect_tests {
    use super::{flush_effect, landing, Removes};
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn each_removed_part_counts_once_by_its_reason() {
        let key = |mid: &str| (mid.to_owned(), "p".to_owned());
        let before = BTreeMap::from([
            (key("cut"), 1_000),
            (key("cut-and-queued"), 100),
            (key("kept"), 7),
            (key("queued"), 20),
            (key("stale"), 5),
        ]);
        let after = BTreeMap::from([
            (key("cut"), 0),
            (key("cut-and-queued"), 0),
            (key("kept"), 7),
            (key("queued"), 6),
            (key("stale"), 1),
        ]);
        let queued = [key("cut-and-queued"), key("queued")];
        let removes = Removes::between(
            &before,
            &after,
            &queued.iter().collect::<BTreeSet<_>>(),
            |mid| mid.starts_with("cut"),
        );
        assert_eq!(
            removes,
            Removes {
                summaries: 1_000,
                drops: 114,
                cleanup: 4
            }
        );
        assert_eq!(removes.total(), 1_118);
    }

    #[test]
    fn flush_effect_names_only_what_lands() {
        for (drops, cleanup, normal, summary, memories, both) in [
            (
                false,
                false,
                "Brings what this chat is shown up to date in one rebuild",
                "Replaces the summarized messages with their summaries in one rebuild",
                "Shows the changed memories in one rebuild",
                "Replaces the summarized messages with their summaries and shows the changed memories in one rebuild",
            ),
            (
                true,
                false,
                "Lands queued drops in one rebuild",
                "Replaces the summarized messages with their summaries and lands queued drops in one rebuild",
                "Shows the changed memories and lands queued drops in one rebuild",
                "Replaces the summarized messages with their summaries, shows the changed memories and lands queued drops in one rebuild",
            ),
            (
                false,
                true,
                "Lands cleanup in one rebuild",
                "Replaces the summarized messages with their summaries and lands cleanup in one rebuild",
                "Shows the changed memories and lands cleanup in one rebuild",
                "Replaces the summarized messages with their summaries, shows the changed memories and lands cleanup in one rebuild",
            ),
            (
                true,
                true,
                "Lands queued drops and cleanup in one rebuild",
                "Replaces the summarized messages with their summaries and lands queued drops and cleanup in one rebuild",
                "Shows the changed memories and lands queued drops and cleanup in one rebuild",
                "Replaces the summarized messages with their summaries, shows the changed memories and lands queued drops and cleanup in one rebuild",
            ),
        ] {
            let lands = landing(drops, cleanup);
            assert_eq!(flush_effect(false, false, lands), normal);
            assert_eq!(flush_effect(true, false, lands), summary);
            assert_eq!(flush_effect(false, true, lands), memories);
            assert_eq!(flush_effect(true, true, lands), both);
        }
    }
}

/// How many tokens a flush takes out of the request, by the reason they go.
/// Each part counts once: a queued one as a drop, also when a summary stands
/// for it.
#[derive(Debug, Default, PartialEq)]
struct Removes {
    summaries: u64,
    drops: u64,
    cleanup: u64,
}

impl Removes {
    /// Compare what each part costs before and after. `summarized` says
    /// whether the new cut leaves a message out.
    fn between(
        before: &BTreeMap<lanes::PartKey, u64>,
        after: &BTreeMap<lanes::PartKey, u64>,
        queued: &BTreeSet<&lanes::PartKey>,
        summarized: impl Fn(&str) -> bool,
    ) -> Self {
        let mut removes = Self::default();
        for (key, tokens) in before {
            let gone = tokens.saturating_sub(after.get(key).copied().unwrap_or(0));
            *if queued.contains(key) {
                &mut removes.drops
            } else if summarized(&key.0) {
                &mut removes.summaries
            } else {
                &mut removes.cleanup
            } += gone;
        }
        removes
    }

    fn total(&self) -> u64 {
        self.summaries + self.drops + self.cleanup
    }
}

struct Plan {
    preview: Preview,
    built: Option<(View, Box<Session>)>,
    parts: u64,
    removed: u64,
    after: u64,
}

impl Session {
    pub(super) fn command_snapshot(&mut self) -> Self {
        let validation = std::mem::take(&mut self.view_validation);
        let snapshot = self.clone();
        self.view_validation = validation;
        snapshot
    }

    pub(super) fn install_command_snapshot(&mut self, snapshot: Self) {
        let validation = std::mem::take(&mut self.view_validation);
        // The view decision records are a log of the views ck-mc built, and
        // the store keeps them row by row. A view offered during the attempt
        // may already have its row, so its record stays, with any status
        // change not yet written, and the row is kept up to date.
        let decisions = std::mem::take(&mut self.app_decisions);
        let unsaved = std::mem::take(&mut self.app_decisions_unsaved);
        let revision = self.app_decisions_revision;
        // Facts learned from the runner's refusals are not part of the
        // attempted rebuild. Keep them so the next pass doesn't repeat it.
        let move_floor = self.move_floor.take();
        let move_floor_unplaced_logged = std::mem::take(&mut self.move_floor_unplaced_logged);
        let (numbers_refused, numbers_views_held) =
            (self.numbers_refused.take(), self.numbers_views_held);
        let numbers_unknown_tags = std::mem::take(&mut self.numbers_unknown_tags);
        let disproved_floor = self.disproved_floor.take();
        *self = snapshot;
        self.move_floor = move_floor;
        self.move_floor_unplaced_logged = move_floor_unplaced_logged;
        self.numbers_refused = numbers_refused;
        self.numbers_views_held = numbers_views_held;
        self.numbers_unknown_tags = numbers_unknown_tags;
        self.disproved_floor = disproved_floor;
        self.view_validation = validation;
        self.app_decisions = decisions;
        self.app_decisions_unsaved = unsaved;
        self.app_decisions_revision = revision;
    }
    /// A request id is unique within one session; the same id on another
    /// session is a different run. Reusing an id here with a different request
    /// (other args, preview version, or caller details the app relayed) is a
    /// conflict, detected by the digest of the whole request.
    pub(super) fn command_replay(
        &mut self,
        request: &ModuleRunRequest,
        digest: &str,
    ) -> Option<RunReply> {
        self.command_answers = self.command_answers_for_save();
        self.command_answers
            .iter()
            .find(|answer| answer.request_id == request.request_id)
            .map(|answer| {
                if answer.request_digest == digest {
                    answer.answer.clone()
                } else {
                    RunReply::new("request_conflict")
                }
            })
    }

    /// Every persistence path uses this projection, including ordinary worker
    /// checkpoints. Empty lists stay absent so sessions without commands keep
    /// their previous JSON shape and need no database migration.
    pub(super) fn command_answers_for_save(&self) -> Arc<Vec<crate::store::CommandAnswer>> {
        let cutoff = wall_now().saturating_sub(ANSWER_RETENTION_MS);
        if self
            .command_answers
            .iter()
            .all(|answer| answer.stored_at >= cutoff)
        {
            return Arc::clone(&self.command_answers);
        }
        Arc::new(
            self.command_answers
                .iter()
                .filter(|answer| answer.stored_at >= cutoff)
                .cloned()
                .collect(),
        )
    }
    pub(super) fn command_managed(&self) -> bool {
        self.command_unmanaged().is_none()
    }

    /// Why commands can't act on the session now, as the reason a preview
    /// gives: not managed, or views held until a summary passes history the
    /// runner serves without part numbers (no view could land a flush, and
    /// a preview built on a snapshot would blame the queue for it).
    pub(super) fn command_unmanaged(&self) -> Option<&'static str> {
        if !(self.compacting()
            && self.management.managed()
            && !self.suspended
            && self.index_ready
            && !self.latest_unknown
            && self.transcript_behind.is_none()
            && !self.short_of_move_floor())
        {
            return Some("not_managed");
        }
        self.short_of_numbers_floor()
            .then_some("waiting_for_numbers_summary")
    }

    /// The preview of a session commands can't act on now.
    pub(super) fn command_unavailable(&self) -> Preview {
        let mut preview = crate::user_commands::unavailable();
        if let Some(reason) = self.command_unmanaged() {
            preview.reason = Some(reason.into());
        }
        preview
    }

    pub(crate) fn command_preview(&mut self, settings: &Settings, id: &str) -> Preview {
        debug_assert_eq!(id, "flush");
        if !self.command_managed() {
            return self.command_unavailable();
        }
        self.flush_plan(settings).preview
    }

    pub(super) fn flush_reason(&self, settings: &Settings) -> Option<&'static str> {
        if self.signed_thinking_held(&self.pressure(), settings) {
            Some("thinking_hold")
        } else if self.summarizing {
            Some("summary_running")
        } else {
            None
        }
    }

    /// Build only on a complete session copy. Deriving Clone on Session makes
    /// new fields part of the copy automatically, so a hand-kept list of fields
    /// can't miss a future builder decision or app-read state. The one thing
    /// copied back is the view builder's validation cache: it only remembers
    /// which inserted text and images already passed validation, which is true
    /// whether or not the flush runs.
    fn planned_flush(&mut self, settings: &Settings) -> Option<(View, Box<Session>)> {
        let mut planned = self.command_snapshot();
        std::mem::swap(&mut self.view_validation, &mut planned.view_validation);
        let (view, _) = planned.build_for(settings, None, false, None, true);
        std::mem::swap(&mut self.view_validation, &mut planned.view_validation);
        view.map(|view| (view, Box::new(planned)))
    }

    fn flush_memory_changes(&self, view: &View, planned: &Self) -> u64 {
        if !view.edits.iter().any(|edit| head::is_head(&edit.op)) {
            return 0;
        }
        let Some(after) = planned
            .next_baseline
            .as_deref()
            .or(planned.baseline.as_deref())
        else {
            return 0;
        };
        // A later offer may already carry changes the runner hasn't applied.
        // Its rollback snapshot holds the baseline of the view before it.
        let before = self
            .unconfirmed
            .iter()
            .find(|pending| {
                pending
                    .before
                    .latest
                    .as_ref()
                    .is_some_and(|view| view.version == self.newest_applied)
            })
            .map_or(self.baseline.as_deref(), |pending| {
                pending.before.baseline.as_deref()
            });
        after.memory_changes_since(before)
    }

    fn flush_plan(&mut self, settings: &Settings) -> Plan {
        let reason = self.flush_reason(settings);
        let built = if reason.is_none() {
            self.planned_flush(settings)
        } else {
            None
        };
        let view = built.as_ref().map(|(view, _)| view);
        let covered = built
            .as_ref()
            .map(|(_, state)| state.next_covered.as_slice())
            .unwrap_or_default();
        let (old, old_head) = self.command_costs(self.latest.as_ref());
        let (new, new_head) = self.command_costs(view.or(self.latest.as_ref()));
        let queued: BTreeSet<_> = covered
            .iter()
            .filter(|key| self.queued.contains(*key))
            .collect();
        let cut = view
            .and_then(move_floor::cut_of)
            .and_then(|mid| self.index.cut_ordinal_of(mid));
        let removes = Removes::between(&old, &new, &queued, |mid| {
            cut.zip(self.index.ordinal_of(mid))
                .is_some_and(|(cut, ordinal)| ordinal <= cut)
        });
        let old_total = old.values().sum::<u64>() + old_head;
        let new_total = new.values().sum::<u64>() + new_head;
        let now = self.pressure().last_prompt_tokens.unwrap_or(old_total);
        let after = now.saturating_add(new_total).saturating_sub(old_total);
        let reason = reason.or_else(|| {
            if view.is_some() {
                return None;
            }
            let edited = self.edited(self.cut);
            let (context, _, cutoff) = Self::lane_context(
                &self.index,
                &edited,
                settings,
                &self.conditions,
                self.features.keep_first_message,
                self.signed_floor(),
            );
            let held = !self.queued.is_empty()
                && self
                    .queued
                    .iter()
                    .all(|key| lanes::in_protected_tail(&context, key, cutoff));
            Some(if held {
                "queued_in_recent_tail"
            } else {
                "nothing_to_land"
            })
        });
        let rewrites = self.rewrite_tokens(view, &old, old_head);
        // Include protected queued parts too: even a drop that cannot land
        // yet invalidates a confirmation of the previous queue.
        // Approve edit payloads, not view checksums: the latter also cover
        // the newest-message anchor and edit IDs, which can move without
        // changing what the flush does. Size estimates are reply data only.
        let edit_stamp = |view: &View| {
            serde_json::json!({
                "edits": view.edits.iter().map(|edit| &edit.op).collect::<Vec<_>>(),
                "new_signed": view.new_signed,
            })
        };
        let stamp = serde_json::json!({
            "applied": self.newest_applied, "version": self.version,
            "latest": self.latest.as_ref().map(edit_stamp),
            "plan": view.map(edit_stamp), "queue": self.queued,
            "summaries": self.summaries.revision(), "reason": reason,
            "summary_running": self.summarizing, "summary_unshown": self.summary_unshown,
            "summary_wait": self.account_wait.as_ref().map(|w| (&w.refusal.code, w.refusal.until_ms)),
            "usable": pass::usable_window(&self.conditions),
        });
        let version = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&stamp).expect("stamp"))
        );
        let mut preview = Preview::new(version, reason.is_none());
        preview.reason = reason.map(str::to_owned);
        if reason.is_none() {
            let memory_changes = built.as_ref().map_or(0, |(view, planned)| {
                self.flush_memory_changes(view, planned)
            });
            let lands = landing(!queued.is_empty(), removes.cleanup > 0);
            let summaries_wait = self.features.summarizer && self.summaries_await_view();
            preview.effect = Some(
                if !summaries_wait
                    && self.baseline.is_none()
                    && built
                        .as_ref()
                        .is_some_and(|(_, planned)| planned.next_baseline.is_some())
                {
                    format!(
                        "Shows this chat its project's memories and documents{} in one rebuild",
                        lands.map_or_else(String::new, |what| format!(", and lands {what}"))
                    )
                } else {
                    // A chat without a head gets all memories with its first one;
                    // none of them changed for it.
                    let memories = memory_changes > 0 && self.baseline.is_some();
                    flush_effect(summaries_wait, memories, lands)
                },
            );
            // A list of commands shows only the first fact beside the effect.
            let mut facts: Vec<_> = [
                (
                    "Memory changes",
                    memory_changes,
                    "count",
                    Some(Noun::Memory),
                    false,
                ),
                ("Summaries replace", removes.summaries, "tokens", None, true),
                (
                    "Queued drops",
                    queued.len() as u64,
                    "count",
                    Some(Noun::Part),
                    false,
                ),
                ("Drops remove", removes.drops, "tokens", None, true),
                ("Cleanup removes", removes.cleanup, "tokens", None, true),
            ]
            .into_iter()
            .filter(|(_, value, ..)| *value > 0)
            .map(|(label, value, unit, noun, approx)| number(label, value, unit, noun, approx))
            .collect();
            facts.push(number("Rewrites once", rewrites, "tokens", None, true));
            preview.facts = Some(facts);
            let usable = pass::usable_window(&self.conditions).max(1) as f64;
            let mut figure = Figure::new("Context after", after as f64 / usable, "ratio");
            figure.was = Some(now as f64 / usable);
            preview.figure = Some(figure);
        }
        let parts = queued.len() as u64;
        Plan {
            preview,
            built,
            parts,
            removed: removes.total(),
            after,
        }
    }

    pub(crate) async fn command_run<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        request: &ModuleRunRequest,
    ) -> Result<RunReply, ErrorBody> {
        let digest = format!(
            "{:x}",
            Sha256::digest(
                serde_jcs::to_vec(request).map_err(|_| crate::user_commands::invalid("request"))?
            )
        );
        if let Some(answer) = self.command_replay(request, &digest) {
            return Ok(answer);
        }
        if let Some(reason) = self.command_unmanaged() {
            return Ok(RunReply::new(if request.preview_version == "unmanaged" {
                // A chat whose transcript or applied view is not read yet
                // ends that state by itself: the person tries again.
                if reason == "not_managed" && self.switch_unmanaged().is_some_and(ends_by_itself) {
                    NOT_READY
                } else {
                    reason
                }
            } else {
                "preview_stale"
            }));
        }
        if request.id == "wrapup" {
            return self.wrapup_command_run(settings, request, digest);
        }
        let before = self.command_snapshot();
        let mut plan = self.flush_plan(settings);
        if plan.preview.version != request.preview_version {
            return Ok(RunReply::new("preview_stale"));
        }
        if let Some(reason) = plan.preview.reason {
            return Ok(RunReply::new(reason));
        }
        if self.command_answers.len() >= MAX_ANSWERS {
            return Err(ErrorBody::new(
                "command_capacity",
                "Command answer storage is full for this session.",
            ));
        }
        let Some((view, state)) = plan.built.take() else {
            return Err(outcome_unknown());
        };
        self.install_command_snapshot(*state);
        let mut reply = RunReply::new("scheduled");
        reply.facts = Some(vec![
            number(
                "Parts dropped",
                plan.parts,
                "count",
                Some(Noun::Part),
                false,
            ),
            number("Tokens removed", plan.removed, "tokens", None, true),
            number("Prompt after", plan.after, "tokens", None, true),
        ]);
        Arc::make_mut(&mut self.command_answers).push(crate::store::CommandAnswer {
            request_id: request.request_id.clone(),
            request_digest: digest,
            answer: reply.clone(),
            stored_at: wall_now(),
            principal: cortexkit_role_user_commands::ADMITTED_CALLER.into(),
            caller: request.caller.clone(),
        });
        self.app_cause = "explicit_flush".into();
        // Publication saves the scheduled answer and its possibly-delivered
        // view in one document, before the runner can receive the view. A
        // call whose answer was lost counts as delivered: the runner may
        // hold the view, and the next notice offers it again if it doesn't.
        let (delivered, durable, host_refusal) = self.publish_recorded(client, view).await;
        if delivered {
            return Ok(reply);
        }
        let version = self.version;
        let mut answer = self
            .command_answers
            .last()
            .expect("new command answer")
            .clone();
        // A person's failed attempt is not an automatic retry. Restore every
        // pre-run decision, including refusal history and app state, rather
        // than saving the ordinary pass's repeated-refusal penalties.
        self.install_command_snapshot(before);
        // The rejected edits go away, but the app's own compaction did happen.
        if let Some(refusal) = &host_refusal {
            self.take_host_refusal(refusal);
        }
        self.version = self.version.max(version);
        answer.answer = RunReply::new("failed");
        answer.stored_at = wall_now();
        let failed = answer.answer.clone();
        Arc::make_mut(&mut self.command_answers).push(answer);
        if self.save().is_err() {
            // Do not expose a failed answer that was never saved. Restore the
            // last durable view and answer together; retries then see exactly
            // the same recovery state as a restarted worker.
            if let Some(mut durable) = durable {
                durable.move_floor.clone_from(&self.move_floor);
                self.restore(durable);
                if let Some(refusal) = &host_refusal {
                    self.take_host_refusal(refusal);
                }
            } else {
                Arc::make_mut(&mut self.command_answers).pop();
            }
            return Err(outcome_unknown());
        }
        Ok(failed)
    }

    fn command_costs(&self, view: Option<&View>) -> (BTreeMap<lanes::PartKey, u64>, u64) {
        let rendered = self.rendered_view(view);
        self.served_costs(rendered.iter().flat_map(|v| &v.edits).map(|e| &e.op))
    }

    /// Per-part costs after replaying edits, including retained placeholders.
    /// A history cut leaves out every part of each message through its boundary,
    /// so previews and emergency credit both price the request as served.
    pub(super) fn served_costs<'a>(
        &self,
        ops: impl IntoIterator<Item = &'a EditOp>,
    ) -> (BTreeMap<lanes::PartKey, u64>, u64) {
        self.served_costs_with(ops, |text| self.counter().count(text))
    }

    pub(super) fn served_costs_with<'a>(
        &self,
        ops: impl IntoIterator<Item = &'a EditOp>,
        count_text: impl Fn(&str) -> u64,
    ) -> (BTreeMap<lanes::PartKey, u64>, u64) {
        let mut edits = ServedEdits::default();
        let mut head = 0;
        for op in ops {
            if !self.served_op(op) {
                continue;
            }
            if let EditOp::Insert { message, .. } = op {
                head += message.texts.iter().map(|t| count_text(t)).sum::<u64>();
                head += message.images.len() as u64 * tokens::IMAGE_TOKENS;
            } else {
                edits.add(op, &self.index);
            }
        }
        let mut costs = BTreeMap::new();
        let signed_floor = self.signed_floor();
        for entry in self.index.entries() {
            for part in crate::neutral::carried_parts(entry) {
                let stripped = signed_floor.is_some_and(|floor| entry.ordinal <= floor)
                    && matches!(part.body, PartBody::Reasoning { .. });
                let cost = if stripped {
                    0
                } else {
                    edits.cost(entry, part, &count_text)
                };
                costs.insert((entry.mid.clone(), part.id.clone()), cost);
            }
        }
        (costs, head)
    }

    /// How many tokens of the messages `from..until` the current view still
    /// serves: what a cut through them takes out of the next request. Output
    /// already dropped counts as its placeholder, output still sent in full.
    ///
    /// Counting stops at `enough`, so a larger answer only says that at least
    /// that much is served. The work grows with the messages asked about and
    /// the view's edits, never with the chat's other messages.
    pub(super) fn served_tokens_in(&self, from: u64, until: u64, enough: u64) -> u64 {
        let rendered = self.rendered_view(self.latest.as_ref());
        let mut edits = ServedEdits::default();
        for edit in rendered.iter().flat_map(|view| &view.edits) {
            let in_range = match &edit.op {
                EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => self
                    .index
                    .ordinal_of(mid)
                    .is_some_and(|ordinal| ordinal >= from && ordinal < until),
                EditOp::Cut { .. } => true,
                _ => false,
            };
            if in_range {
                edits.add(&edit.op, &self.index);
            }
        }
        let entries = self.index.entries();
        let low = entries.partition_point(|entry| entry.ordinal < from);
        let high = entries
            .partition_point(|entry| entry.ordinal < until)
            .max(low);
        let signed_floor = self.signed_floor();
        let count_text = self.count_served_text();
        let mut served = 0;
        for entry in &entries[low..high] {
            if served >= enough {
                break;
            }
            #[cfg(test)]
            SERVED_ENTRIES_WEIGHED.with(|weighed| weighed.set(weighed.get() + 1));
            served += crate::neutral::carried_parts(entry)
                .filter(|part| !lanes::stripped_by_floor(signed_floor, entry, part))
                .map(|part| edits.cost(entry, part, &count_text))
                .sum::<u64>();
        }
        served
    }

    fn rewrite_tokens(
        &self,
        view: Option<&View>,
        old: &BTreeMap<lanes::PartKey, u64>,
        old_head: u64,
    ) -> u64 {
        let Some(view) = view else {
            return 0;
        };
        let changed: Vec<_> = view
            .edits
            .iter()
            .filter(|edit| {
                !self
                    .latest
                    .as_ref()
                    .is_some_and(|v| v.edits.iter().any(|e| e.op == edit.op))
            })
            .collect();
        if changed
            .iter()
            .any(|e| matches!(e.op, EditOp::Insert { .. } | EditOp::Cut { .. }))
        {
            // The baseline stays cached. The delta and conversation after it
            // are the suffix rewritten by a head refresh.
            let m0 = self
                .latest
                .as_ref()
                .into_iter()
                .flat_map(|v| &v.edits)
                .filter_map(|e| match &e.op {
                    EditOp::Insert { message, .. } if message.id == head::M0_ID => Some(
                        message
                            .texts
                            .iter()
                            .map(|t| self.counter().count(t))
                            .sum::<u64>()
                            + message.images.len() as u64 * tokens::IMAGE_TOKENS,
                    ),
                    _ => None,
                })
                .sum::<u64>();
            return old.values().sum::<u64>() + old_head.saturating_sub(m0);
        }
        let ordinals: std::collections::HashMap<_, _> = self
            .index
            .entries()
            .iter()
            .map(|entry| (entry.mid.as_str(), entry.ordinal))
            .collect();
        let first = changed
            .iter()
            .filter_map(|e| match &e.op {
                EditOp::Drop { mid, .. } | EditOp::Replace { mid, .. } => {
                    ordinals.get(mid.as_str()).copied()
                }
                _ => None,
            })
            .min()
            .unwrap_or(u64::MAX);
        self.index
            .entries()
            .iter()
            .filter(|e| e.ordinal >= first)
            .flat_map(|e| {
                crate::neutral::carried_parts(e).map(|p| {
                    old.get(&(e.mid.clone(), p.id.clone()))
                        .copied()
                        .unwrap_or(0)
                })
            })
            .sum()
    }
}

#[cfg(test)]
thread_local! {
    /// How many messages [`Session::served_tokens_in`] weighed, for the tests
    /// that hold its work to the messages it is asked about.
    pub(crate) static SERVED_ENTRIES_WEIGHED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// A view's edits that change what a message's parts cost, by part.
#[derive(Default)]
struct ServedEdits<'a> {
    drops: BTreeSet<(&'a str, &'a str)>,
    messages: BTreeSet<&'a str>,
    replacements: BTreeMap<(&'a str, &'a str), Vec<(&'a str, &'a Value)>>,
    cut: Option<u64>,
}

impl<'a> ServedEdits<'a> {
    fn add(&mut self, op: &'a EditOp, index: &Index) {
        match op {
            EditOp::Drop {
                mid,
                part: Some(part),
            } => {
                self.drops.insert((mid, part));
            }
            EditOp::Drop { mid, part: None } => {
                self.messages.insert(mid);
            }
            EditOp::Replace {
                mid,
                part,
                field,
                value,
                ..
            } => {
                self.replacements
                    .entry((mid, part))
                    .or_default()
                    .push((field, value));
            }
            EditOp::Cut { through } => self.cut = index.ordinal_of(through),
            _ => {}
        }
    }

    /// What `part` of `entry` costs once these edits are applied.
    fn cost(&self, entry: &Entry, part: &Part, count_text: impl Fn(&str) -> u64) -> u64 {
        let key = (entry.mid.as_str(), part.id.as_str());
        if self.cut.is_some_and(|cut| entry.ordinal <= cut)
            || self.messages.contains(key.0)
            || self.drops.contains(&key)
        {
            return 0;
        }
        let mut cost = tokens::part(part);
        let Some(edits) = self.replacements.get(&key) else {
            return cost;
        };
        let replaces_output = edits.iter().any(|(field, _)| *field == "output");
        for (field, value) in edits {
            let text = value.as_str().unwrap_or("");
            match (*field, &part.body) {
                ("output", PartBody::Tool(tool)) => {
                    cost = cost.saturating_sub(tokens::tool_result(part, tool)) + count_text(text);
                }
                ("text", _) => cost = count_text(text),
                _ => {}
            }
        }
        // Replacing the output already removes the entire result,
        // attachments included. An attachment-only replay instead
        // keeps the output, so subtract only media no longer sent.
        if let PartBody::Tool(tool) = &part.body {
            if let Some(kept) = edits
                .iter()
                .rev()
                .find(|(field, _)| *field == "attachments" && !replaces_output)
                .and_then(|(_, value)| value.as_array())
            {
                let removed: u64 = tool
                    .attachments()
                    .iter()
                    .filter(|a| !kept.iter().any(|id| id.as_str() == Some(&a.id)))
                    .map(|a| tokens::attachment(&a.item))
                    .sum();
                cost = cost.saturating_sub(removed.min(tokens::tool_result(part, tool)));
            }
        }
        cost
    }
}
