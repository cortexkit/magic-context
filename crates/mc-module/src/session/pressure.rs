//! Pressure: whether a pass may rebuild, and the readings and conditions that
//! decide it.

use super::*;
use cortexkit_role_compaction::read::Role;

/// The largest transcript that is rewritten only to show a chat its first
/// history head, in estimated tokens. It holds the first steps of an agent's
/// first turn. The provider writes these tokens to its cache once more.
const FIRST_HEAD_TOKENS: u64 = 30_000;

/// How many views a chat that holds none may offer before the rule for its
/// first history head stops asking for one. A refusal is usually a race with
/// the first turn, which the next notice wins; a runner that keeps refusing
/// must not cost a rebuild at every notice.
pub(super) const FIRST_HEAD_TRIES: u8 = 3;

/// What a history head without summaries is rendered from. While it stays the
/// same, a chat that had nothing to show still has nothing to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HeadSources {
    shape: head::Shape,
    /// Which memories the chat's memory context lets it see.
    reader: String,
    project: Option<String>,
    workspace: Option<String>,
    /// The memories' revision; `None` for a session without a store.
    memories: Option<i64>,
    /// The project folder and the state of its two documents.
    docs: Option<(String, crate::project_docs::DocsState)>,
}

/// How many different readings from before the applied view are ignored: the
/// two that [`Session::judge_reading`] names, and one more for a notice that
/// waited longer.
const MAX_LATE_READINGS: usize = 3;

impl Session {
    pub(super) fn confirmed_thinking_edits(&self) -> Option<lanes::Edited> {
        // Accepted views can wait for the next step. Until the runner says
        // it applied one, its drops cannot release the hold or admit age clearing.
        let view = self.applied_copy()?;
        let rendered = self.rendered_view(Some(view))?;
        Some(lanes::Edited::of(Some(&rendered), &self.index, None))
    }

    pub(super) fn applied_copy(&self) -> Option<&View> {
        self.latest
            .iter()
            .chain(
                self.unconfirmed
                    .iter()
                    .filter_map(|p| p.before.latest.as_ref()),
            )
            .find(|view| view.version == self.newest_applied)
    }

    /// Whether the turn has heavy signed thinking while a stale reading can't
    /// say if usage is under the hold's cap. A fold then waits for a current
    /// reading, as the hold would make it wait.
    pub(super) fn signed_thinking_unjudged(&self) -> bool {
        self.reading_stale
            && pass::heavy_signed_turn_in_view(
                self.index.entries(),
                &self.conditions,
                self.signed_floor(),
                self.confirmed_thinking_edits().as_ref(),
            )
    }

    pub(super) fn signed_thinking_held(&self, pressure: &Conditions, settings: &Settings) -> bool {
        pass::signed_thinking_hold_in_view(
            self.index.entries(),
            pressure,
            settings,
            self.signed_floor(),
            || self.confirmed_thinking_edits(),
        )
    }

    /// Whether a chat with a history head holds no view, has something to
    /// show in one and is still small. A runner sets a chat up when its first
    /// message is already in the transcript, and its first request doesn't
    /// wait for a view. Without this rule the docs, the memories and the user
    /// profile would then wait for the execute threshold, for days in a chat
    /// with a large window. It waits for the first reply: a view built before
    /// it can't name the signed thinking that the new messages in front of it
    /// invalidate. The signed-thinking hold doesn't apply, because the first
    /// turn alone can outgrow [`FIRST_HEAD_TOKENS`].
    ///
    /// A chat that may write memories always has something to show: the names
    /// of its categories. In any other chat of a project without memories and
    /// docs, the first thing to show can come in the middle of a turn, and up
    /// to [`FIRST_HEAD_TOKENS`] are then written to the cache again. That is
    /// accepted: it happens at most once in a chat.
    fn first_head_due(&mut self, settings: &Settings) -> bool {
        if !self.features.summarizer || !self.may_try_first_view() {
            return false;
        }
        let entries = self.index.entries();
        let mut tokens = 0;
        entries.iter().any(|entry| entry.role == Role::Assistant)
            && entries.iter().all(|entry| {
                tokens += entry_tokens(entry);
                tokens <= FIRST_HEAD_TOKENS
            })
            && self.has_head_to_show(settings)
    }

    /// Whether the chat neither holds nor awaits a view. One it offered is its
    /// latest until the runner refuses it. The number of the newest view
    /// doesn't say so: a view that never arrived keeps its number, because no
    /// number may be used twice. A chat whose runner lost an applied view is
    /// left out, since `lost_view_due` has its own rule and bound.
    pub(super) fn awaits_first_view(&self) -> bool {
        self.latest.is_none()
            && !self.latest_unknown
            && self.newest_applied == 0
            && !self.lost_view_due
    }

    pub(super) fn may_try_first_view(&self) -> bool {
        self.awaits_first_view() && self.first_view_tries < FIRST_HEAD_TRIES
    }

    /// Count a view the chat is about to offer while it holds none (see
    /// [`FIRST_HEAD_TRIES`]).
    pub(super) fn count_first_view(&mut self) {
        if self.awaits_first_view() {
            self.first_view_tries = self.first_view_tries.saturating_add(1);
        }
    }

    /// Whether a history head would show anything. A chat with nothing to
    /// show stays without a view for as long as it is small, so this runs at
    /// each of its notices: it renders nothing, and looks at the memories and
    /// documents again only after they changed.
    pub(super) fn has_head_to_show(&mut self, settings: &Settings) -> bool {
        if self.wrapup_visible_summaries() != 0 {
            return true;
        }
        // The first memory of a new project would otherwise be saved under a
        // guessed category.
        if self.guide_at(settings).is_some() && self.memory_categories().guide().is_some() {
            return true;
        }
        // Sources that can't be read now are asked for at the next notice.
        let Some(sources) = self.head_sources(settings) else {
            return false;
        };
        if self.empty_head.as_ref() == Some(&sources) {
            return false;
        }
        let docs = || {
            self.project.as_ref().is_some_and(|project| {
                !crate::project_docs::read_project_docs_canonical(&project.root)
                    .rendered_block
                    .is_empty()
            })
        };
        let Some(memory) = self.has_memory_to_show(&sources) else {
            return false;
        };
        let shows = memory || (settings.project_docs_enabled && docs());
        if !shows {
            self.empty_head = Some(sources);
        }
        shows
    }

    /// Whether a head may show a memory or a user profile line, or `None`
    /// when that can't be read.
    fn has_memory_to_show(&self, sources: &HeadSources) -> Option<bool> {
        let Some(db) = self.db.as_ref().filter(|_| sources.shape.memory_enabled) else {
            return Some(false);
        };
        let now = crate::memory_writes::now_ms();
        db.with_connection(|conn| {
            crate::head_memories::any_session_row(
                conn,
                sources.project.as_deref(),
                sources.workspace.as_deref(),
                sources.shape.agent_memory_owner.as_deref(),
                now,
                &sources.reader,
            )
        })
        .ok()
    }

    /// What a head without summaries would be rendered from now, or `None`
    /// when the memories' revision can't be read.
    pub(super) fn head_sources(&self, settings: &Settings) -> Option<HeadSources> {
        let memories = match &self.db {
            Some(db) => Some(
                db.with_connection(|conn| crate::memory_changed::revision(conn))
                    .ok()?,
            ),
            None => None,
        };
        Some(HeadSources {
            shape: self.head_shape(settings),
            reader: crate::memory_profile::visibility::Reader::for_session(
                self.memory_context.as_ref(),
            )
            .sql_arg()
            .to_owned(),
            project: self.memory_project().map(str::to_owned),
            workspace: self.memory_workspace().map(str::to_owned),
            memories,
            docs: self
                .project
                .as_ref()
                .filter(|_| settings.project_docs_enabled)
                .map(|project| {
                    (
                        project.root.clone(),
                        crate::project_docs::docs_state(&project.root),
                    )
                }),
        })
    }

    /// Whether the session's own state lets this pass rebuild: a stale head,
    /// a first head due, or an execute pass with no summary on its way (or in
    /// the force band) and no signed-thinking hold. A notice asks this after admitting a
    /// summary run; a ride whose causes only say the provider forgot its
    /// cache asks it too, but never starts a summary.
    pub(super) fn rebuild_permitted(&mut self, settings: &Settings) -> bool {
        let (hold, execute, force) = {
            let pressure = self.pressure();
            (
                self.signed_thinking_held(&pressure, settings),
                pass::at_execute(&pressure, settings),
                pass::in_force_band(&pressure, settings),
            )
        };
        let fold_held = hold || self.signed_thinking_unjudged();
        // A fold for a settings or window change waits out a heavy-thinking
        // turn, as an execute pass does: re-rendering `m[0]` then would drop
        // the signed thinking the model just paid for. The change is found
        // again on the next pass. A head made stale by an undo or a restore
        // can't wait: it shows history that no longer holds.
        if self.agent_head_owner_changed() || (!fold_held && self.head_shape_changed(settings)) {
            self.fold_due = true;
            self.head_stale = true;
        }
        // Summaries that reached the history without part numbers lift the
        // views held back below it: the runner no longer serves the older
        // view, which cut before that history.
        self.head_stale
            || self.numbers_view_due()
            || self.first_head_due(settings)
            || (execute && (force || !self.summary_on_its_way(settings)) && !hold)
    }

    /// Judge the reading the conditions just taken carry, once the notice's
    /// or ride's `applied_view` is settled. A reading whose `last_prompt_view`
    /// is older than the view the runner applies, or is 0 (no view) once one
    /// is applied, measured bytes the runner no longer sends: a runner takes
    /// a view while a request is in flight, and that request's size arrives
    /// after the new view went out. Acting on it would build a second view
    /// for pressure the first one already relieved, and rewrite the cache
    /// again for nothing. A reading with no view version is judged only
    /// against the prompt sizes the newest view was built on or ignored
    /// ([`Session::judge_spent_reading`]): the runner could not tie it to a
    /// request, and a repeat of such a size is a measurement from before the
    /// view. So is every reading while the runner's view versions are
    /// disregarded (`prompt_views_untrusted`, below).
    ///
    /// A reading older than a view the runner accepted from ck-mc but does
    /// not apply yet is stale for the same reason ([`Session::newest_accepted`]):
    /// the runner keeps an accepted view pending until its next step and
    /// reports the view before it as applied until then, and renders every
    /// request from then on with the accepted view but at most one. Two
    /// requests can be measured under the older view after acceptance: the
    /// one already in flight when the runner accepted (a session has one
    /// step in flight at a time), and, when the runner accepted between a
    /// tool's answer and the request that follows it, that request, which a
    /// runner may render before it takes the view. A runner takes an
    /// accepted view one request late at most, never two, so the accepted
    /// views excuse two such measurements, and their repeats. A third,
    /// different one shows the runner rendered a later request without the
    /// view it accepted. ck-mc then stops counting the accepted views, warns
    /// once, and judges this reading and later ones by the applied view
    /// alone; the views stay unconfirmed until the runner applies or refuses
    /// them, or Setup offers them again.
    ///
    /// More than one reading from before the applied view can arrive: a
    /// notice on its way when the view took force still carries the reading
    /// of the request before, and the request in flight brings its own after
    /// that. So up to [`MAX_LATE_READINGS`] different ones are ignored, with
    /// all their repeats. One more means that the runner names a replaced view for
    /// requests it sends now. From then on its view versions are disregarded
    /// (`prompt_views_untrusted`): its readings are judged as if they named no
    /// view, and that reading counts. Every late reading would then build a
    /// view of its own, so the first reading that names the applied view, or
    /// a Setup, restores the trust. A reading stale only against an accepted
    /// view is never part of that check: the view a reading names is right
    /// there, and only the runner's applying of accepted views can be at
    /// fault.
    ///
    /// The stored conditions keep the last reading that was current, not the
    /// stale one, so the apps keep showing the usage they showed rather than
    /// the larger size from before the newest view, and a restart restores a
    /// reading that was current when it came. Pressure decisions read neither
    /// until a reading under the current view arrives ([`Session::pressure`]).
    pub(super) fn judge_reading(
        &mut self,
        previous: (Option<u64>, Option<u64>),
        applied_view: Option<&AppliedView>,
    ) {
        self.reading_stale = false;
        if self.prompt_views_untrusted
            && self
                .conditions
                .last_prompt_view
                .is_some_and(|view| view > 0 && view >= self.newest_applied)
        {
            self.prompt_views_untrusted = false;
            tracing::info!(
                session = %self.key.session,
                applied_view = %self.newest_applied,
                "ck-mc: session: a reading named the applied view again, so the runner's view versions count again"
            );
        }
        if let Some(tokens) = self.unversioned_reading() {
            self.judge_spent_reading(previous, tokens, applied_view);
            return;
        }
        let (Some(tokens), Some(view)) = reading_of(&self.conditions) else {
            return;
        };
        let applied = self.newest_applied;
        let accepted = self.newest_accepted(applied_view);
        if view >= applied.max(accepted) {
            return;
        }
        if view >= applied && !self.excuse_in_flight(tokens, view, accepted) {
            // Judged by the applied view alone, which the reading is not
            // older than.
            return;
        }
        if view < applied {
            let last = self.ignored_reading.filter(|last| last.2 == applied);
            match last {
                // A state saved before all of them were kept holds only this one.
                Some((tokens, view, _)) if self.late_readings.is_empty() => {
                    self.late_readings.push((tokens, view));
                }
                Some(_) => {}
                None => self.late_readings.clear(),
            }
            let known = self.late_readings.contains(&(tokens, view));
            if let Some((ignored_tokens, ignored_view, _)) =
                last.filter(|_| !known && self.late_readings.len() >= MAX_LATE_READINGS)
            {
                self.prompt_views_untrusted = true;
                self.ignored_reading = None;
                self.late_readings.clear();
                tracing::warn!(
                    session = %self.key.session,
                    applied_view = %applied,
                    prompt_tokens = %tokens,
                    view_version = %view,
                    %ignored_tokens,
                    %ignored_view,
                    "ck-mc: session: too many different readings named a replaced view; readings count whatever view they name until one names the applied view"
                );
                return;
            }
            if !known {
                self.late_readings.push((tokens, view));
            }
            self.ignored_reading = Some((tokens, view, applied));
        }
        self.reading_stale = true;
        self.note_older_reading(tokens, view);
        let accepted_note = if accepted > applied {
            format!(", accepted {accepted}")
        } else {
            String::new()
        };
        tracing::info!(
            session = %self.key.session,
            prompt_tokens = %tokens,
            view_version = %view,
            applied_view = %applied,
            %accepted_note,
            "ck-mc: session: ignoring a prompt reading from a stale view; waiting for a reading under the current view"
        );
        (
            self.conditions.last_prompt_tokens,
            self.conditions.last_prompt_view,
        ) = previous;
    }

    /// Excuse a reading under an older view than the newest accepted one
    /// (`accepted`) as one of the requests the runner can still measure
    /// under the older view after accepting ([`Unconfirmed::excused`]): the
    /// accepted views record it, and a repeat of it is excused again. A
    /// different reading once an accepted view has excused two stops every
    /// accepted view counting, and returns false.
    fn excuse_in_flight(&mut self, tokens: u64, view: u64, accepted: u64) -> bool {
        let reading = (tokens, view);
        let earlier = self
            .unconfirmed
            .iter()
            .filter(|pending| pending.accepted)
            .find_map(|pending| match pending.excused[..] {
                [first, second] if !pending.excused.contains(&reading) => Some((first, second)),
                _ => None,
            });
        let Some(((first_tokens, first_view), (second_tokens, second_view))) = earlier else {
            // No accepted view holds two other readings, so each has room
            // for this one unless it already holds it.
            for pending in self
                .unconfirmed
                .iter_mut()
                .filter(|pending| pending.accepted)
            {
                if !pending.excused.contains(&reading) {
                    pending.excused.push(reading);
                }
            }
            return true;
        };
        for pending in &mut self.unconfirmed {
            pending.accepted = false;
        }
        tracing::warn!(
            session = %self.key.session,
            accepted_view = %accepted,
            prompt_tokens = %tokens,
            view_version = %view,
            %first_tokens,
            %first_view,
            %second_tokens,
            %second_view,
            applied_view = %self.newest_applied,
            "ck-mc: session: runner accepted a view but measured a later request without it; counting readings against the applied view"
        );
        false
    }

    /// The newest view the runner accepted from ck-mc and still holds
    /// without applying it yet: 0 when there is none. A view leaves the
    /// unconfirmed list the moment the runner refuses it or ck-mc rolls it
    /// back, so it stops counting at once; it also stops counting once a
    /// reading shows the runner rendered a request without it
    /// ([`Session::excuse_in_flight`]). None counts while the runner
    /// applies a view ck-mc doesn't expect (`applied_view`, the one the
    /// notice or ride reports): a runner whose state went back no longer
    /// holds what it accepted, and measures under the view it applies.
    pub(super) fn newest_accepted(&self, applied_view: Option<&AppliedView>) -> u64 {
        if self.runner_differs(applied_view) {
            return 0;
        }
        self.unconfirmed
            .iter()
            .filter(|pending| pending.accepted)
            .map(|pending| pending.view.version)
            .max()
            .unwrap_or(0)
    }

    /// The conditions every pressure decision reads: the execute threshold,
    /// the force band, the summary trigger's pressure, the signed-thinking
    /// hold's cap and the emergency drop's prompt size. After a stale reading
    /// they carry no reading at all, exactly as conditions without
    /// `last_prompt_tokens` do.
    pub(super) fn pressure(&self) -> std::borrow::Cow<'_, Conditions> {
        if !self.reading_stale {
            return std::borrow::Cow::Borrowed(&self.conditions);
        }
        let mut conditions = self.conditions.clone();
        conditions.last_prompt_tokens = None;
        conditions.last_prompt_view = None;
        std::borrow::Cow::Owned(conditions)
    }
}
