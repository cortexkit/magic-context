//! Projection built by a session's own work, never by an app request.
use super::*;
use crate::app_read::Message;
#[cfg(test)]
use crate::app_read::Snapshot;
use serde_json::json;
#[path = "incremental.rs"]
mod incremental;
pub(super) use incremental::Projection;

impl Session {
    /// The session's projection with its rows as the JSON the apps read.
    #[cfg(test)]
    pub(crate) fn app_snapshot(&mut self) -> crate::app_read::Rendered {
        let _ = self.app_update();
        self.app_materialize().rendered()
    }

    pub(super) fn app_record_view(&mut self, view: &View) {
        let model = format!(
            "{}/{}",
            self.conditions.model.provider, self.conditions.model.model
        );
        self.app_capture_head(view);
        let changes = (self.app.last_model.as_ref() != Some(&model))
            .then(|| json!({"prev":self.app.last_model,"new":model}));
        let identity_delta = if changes.is_some() {
            vec!["model"]
        } else {
            Vec::new()
        };
        let materialized = self.next_baseline.as_ref().is_some_and(|next| {
            self.baseline
                .as_ref()
                .is_none_or(|before| before.m0 != next.m0)
        });
        let freed: u64 = self
            .next_covered
            .iter()
            .filter_map(|(mid, part)| self.index.find(mid, part))
            .map(|(_, part)| crate::tokens::part(part))
            .sum();
        self.app_decisions.push(json!({"view_version":view.version, "view_checksum":view.checksum, "status":"offered", "producer_ref":null, "at_ms":crate::app_read::now_ms(), "decision":"publish", "cause":self.app_cause, "changes":{"model":changes, "system_prompt":null, "tool_set":null}, "dropped_count":self.next_covered.len(), "dropped_tokens":freed, "emergency":self.next_latch, "identity_delta":identity_delta, "input_tokens":self.conditions.last_prompt_tokens, "materialized":materialized}));
        if self.app_decisions.len() > crate::store::VIEW_DECISIONS_IN_MEMORY {
            self.app_decisions.remove(0);
        }
        self.app_decisions_revision += 1;
        self.app_decisions_unsaved
            .insert(view.version, crate::store::DecisionWrite::Offered);
        self.app.last_model = Some(model);
    }

    pub(crate) fn app_view_status(&mut self, version: u64, status: &str) {
        if let Some(record) = self
            .app_decisions
            .iter_mut()
            .find(|r| r["view_version"] == version)
        {
            if record["status"] != status {
                record["status"] = json!(status);
                self.app_decisions_revision += 1;
                // A record not written yet is still written whole.
                self.app_decisions_unsaved
                    .entry(version)
                    .or_insert(crate::store::DecisionWrite::StatusChanged);
            }
        }
    }

    /// Write the decision records changed since the last write, one row
    /// each: a new row for a view offered, an update for a status change.
    /// If the store refuses, they stay unsaved for the next write. A record
    /// pushed out of memory before it was written is not written.
    pub(crate) fn app_save_decisions(&mut self) {
        let Some(store) = &self.store else { return };
        if self.app_decisions_unsaved.is_empty() {
            return;
        }
        let written = store.save_app_decisions(&self.key, &self.app_changed_decisions());
        self.app_decisions_written(written);
    }

    /// Save `durable`, the session's state, and the decision records
    /// [`Session::app_save_decisions`] would write, in one transaction.
    /// Nothing is saved, and nothing fails, without a store.
    pub(crate) fn save_state(&mut self, durable: &crate::store::Durable) -> Result<(), String> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let written =
            store.save_with_decisions(&self.key, durable, &self.app_changed_decisions())?;
        self.app_decisions_written(written);
        Ok(())
    }

    fn app_changed_decisions(&self) -> Vec<(crate::store::DecisionWrite, &serde_json::Value)> {
        self.app_decisions_unsaved
            .iter()
            .filter_map(|(version, write)| {
                self.app_decisions
                    .iter()
                    .rev()
                    .find(|record| record["view_version"] == *version)
                    .map(|record| (*write, record))
            })
            .collect()
    }

    fn app_decisions_written(&mut self, written: Result<(), String>) {
        match written {
            Ok(()) => self.app_decisions_unsaved.clear(),
            Err(error) => tracing::warn!(%error, "ck-mc: app reads: saving view decisions failed"),
        }
    }

    pub(super) fn app_confirm_head(&mut self, version: u64) {
        if version == 0 {
            self.app_projection.head_read.confirmed = None;
            return;
        }
        if self
            .app_projection
            .head_read
            .confirmed
            .as_ref()
            .is_some_and(|head| head.version == version)
        {
            return;
        }
        // Confirmation can name an intermediate view while a newer view waits.
        // The next pending view's rollback snapshot owns that view's baseline.
        if self
            .app_projection
            .head_read
            .offered
            .as_ref()
            .is_none_or(|head| head.version != version)
        {
            if let Some(at) = self
                .unconfirmed
                .iter()
                .position(|pending| pending.view.version == version)
            {
                let baseline = self
                    .unconfirmed
                    .get(at + 1)
                    .map_or(self.baseline.as_ref(), |pending| {
                        pending.before.baseline.as_ref()
                    })
                    .cloned();
                let mut state = crate::app_read::head::ReadState::default();
                state.record(
                    &self.unconfirmed[at].view,
                    baseline,
                    &format!(
                        "{}/{}",
                        self.conditions.model.provider, self.conditions.model.model
                    ),
                );
                self.app_projection.head_read.confirmed = state.offered;
            } else if let Some(pending) = self.unconfirmed.first().filter(|pending| {
                pending
                    .before
                    .latest
                    .as_ref()
                    .is_some_and(|view| view.version == version)
            }) {
                let mut state = crate::app_read::head::ReadState::default();
                state.record(
                    pending.before.latest.as_ref().expect("matching view"),
                    pending.before.baseline.clone(),
                    &format!(
                        "{}/{}",
                        self.conditions.model.provider, self.conditions.model.model
                    ),
                );
                self.app_projection.head_read.confirmed = state.offered;
            }
        } else {
            self.app_projection.head_read.confirm(version);
        }
    }

    pub(super) fn app_capture_head(&mut self, view: &View) {
        self.app_projection.head_read.record(
            view,
            self.next_baseline
                .as_ref()
                .or(self.baseline.as_ref())
                .cloned(),
            &format!(
                "{}/{}",
                self.conditions.model.provider, self.conditions.model.model
            ),
        );
    }

    pub(super) fn app_resume_head(&mut self) {
        if let Some(view) = &self.latest {
            self.app_projection.head_read.record(
                view,
                self.baseline.clone(),
                &format!(
                    "{}/{}",
                    self.conditions.model.provider, self.conditions.model.model
                ),
            );
        }
    }

    pub(super) fn app_adopt_head(&mut self) {
        let state = &mut self.app_projection.head_read;
        state.offered = None;
        state.confirmed = None;
        if let Some(view) = &self.latest {
            state.record(
                view,
                self.baseline.clone(),
                &format!(
                    "{}/{}",
                    self.conditions.model.provider, self.conditions.model.model
                ),
            );
            state.confirm(self.newest_applied);
        }
        state.ready = true;
    }
}

/// Attribution is independent of how counts were measured. A runner can supply
/// exact per-part counts here without changing totals or the app reply shape.
struct PartTokens<'a> {
    part: &'a str,
    tokens: Option<u64>,
    estimate: bool,
}
impl<'a> PartTokens<'a> {
    fn unknown(part: &'a str) -> Self {
        Self {
            part,
            tokens: None,
            estimate: true,
        }
    }
    #[cfg(test)]
    fn estimate(part: &'a str, tokens: u64) -> Self {
        Self {
            part,
            tokens: Some(tokens),
            estimate: true,
        }
    }
}
fn breakdown(parts: &[PartTokens<'_>], provider: Option<u64>, window: u64) -> Value {
    let estimated: u64 = parts.iter().filter_map(|part| part.tokens).sum();
    let total = provider.unwrap_or(estimated);
    json!({"managed":{"value":true}, "as_of":{"step_ref":null, "at_ms":null}, "total":{"tokens":total, "source":if provider.is_some() {"provider"} else {"estimate"}}, "context_window":{"tokens":window, "source":"usage"}, "parts":parts.iter().map(|part| json!({"part":part.part,"tokens":part.tokens,"estimate":part.estimate})).collect::<Vec<_>>(), "unattributed":total.saturating_sub(estimated), "estimation_source":"legacy_estimate", "last_user_message_in_history_raw":false})
}

/// The tokens of every `tag` block in a history-head text, counted with
/// `counter`.
fn block_tokens(text: &str, tag: &str, counter: crate::count::Counter) -> u64 {
    let pattern = regex::Regex::new(&format!("(?s)<{tag}(?:\\s[^>]*)?>.*?</{tag}>"))
        .expect("fixed block tag");
    pattern
        .find_iter(text)
        .map(|m| counter.count(m.as_str()))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_compaction::{
        part::Part,
        read::{Entry, Role},
        rules::{EditCost, ProviderRules, SignedParts},
        setup::ModelRef,
    };

    #[test]
    fn app_read_breakdown_accepts_exact_or_estimated_parts_and_provider_total() {
        let parts = [
            PartTokens::estimate("history_raw", 10),
            PartTokens {
                part: "tool_definitions",
                tokens: Some(7),
                estimate: false,
            },
            PartTokens::unknown("system_prompt"),
        ];
        let provider = breakdown(&parts, Some(25), 1000);
        assert_eq!(provider["total"], json!({"tokens":25,"source":"provider"}));
        assert_eq!(provider["unattributed"], 8);
        assert_eq!(provider["parts"][0]["estimate"], true);
        assert_eq!(provider["parts"][1]["estimate"], false);
        assert!(provider["parts"][2]["tokens"].is_null());
        let estimated = breakdown(&parts, None, 1000);
        assert_eq!(estimated["total"], json!({"tokens":17,"source":"estimate"}));
        assert_eq!(estimated["unattributed"], 0);
    }

    #[test]
    fn app_read_stamps_wait_for_confirmed_application_and_decisions_are_bounded() {
        let route = Route {
            session: SessionRef::new("runner", "host", "s"),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        let request = SetupRequest::new(
            crate::catalog::Preset::Worker.as_str(),
            ModelRef::new("p", "m"),
            1000,
            100,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        let mut session = Session::new(&route, &request, Features::NONE, None);
        let mut part = Part::new(
            "p",
            PartBody::Text {
                text: "hello".into(),
            },
        );
        part.tag = Some(2);
        session.index.extend(vec![
            Entry::new(
                1,
                "m1",
                Role::User,
                1,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "task".into(),
                    },
                )],
            ),
            Entry::new(2, "m2", Role::Assistant, 2, vec![part]),
            // A later message, so m2 isn't the one the request ends on and
            // may lose its only part.
            Entry::new(
                3,
                "m3",
                Role::User,
                3,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "next".into(),
                    },
                )],
            ),
        ]);
        let key = ("m2".into(), "p".into());
        session.queued.insert(key.clone());
        session.app.stamps.insert(key.clone(), 123);
        assert_eq!(
            session.app_snapshot().messages["m2"].row["stamped_parts"][0]["stamped_at_ms"],
            123
        );
        let view = session
            .seal(
                vec![EditOp::Drop {
                    mid: "m2".into(),
                    part: Some("p".into()),
                }],
                &[key],
            )
            .unwrap();
        session.accept(view.clone());
        let pending = session.app_snapshot();
        assert_eq!(pending.messages["m2"].row["state"], "raw");
        assert_eq!(
            pending.messages["m2"].row["stamped_parts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
        let applied = session.app_snapshot();
        assert_eq!(applied.messages["m2"].row["state"], "dropped");
        assert!(applied.messages["m2"].row["stamped_parts"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(session.app_decisions[0]["status"], "applied");
        for _ in 0..300 {
            session.app_record_view(&view);
        }
        assert_eq!(session.app_decisions.len(), 256);
        assert!(serde_json::to_value(session.durable()).unwrap()["app"]
            .get("decisions")
            .is_none());
    }

    /// The call can stay in the request as a small stub. Neither size counts
    /// it, so an app doesn't show room that the drop has already given back.
    #[test]
    fn a_dropped_call_has_no_size_left() {
        let mut session = Session::three_calls(
            SessionRef::new("broca", "broca", "s-dropped"),
            ["1", "2", "3"],
            &[("results", Role::User)],
        );
        let sizes = |session: &mut Session| {
            session.app_snapshot().messages["calls"].row["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["kind"] == "tool")
                .map(|item| {
                    (
                        item["state"].as_str().unwrap().to_owned(),
                        item["tokens"].as_u64().unwrap(),
                        item["call_tokens"].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let live = |result, call| ("live".to_owned(), result, call);
        assert_eq!(
            sizes(&mut session),
            [live(1500, 10), ("stamped".into(), 900, 11), live(200, 8)]
        );
        let view = session
            .seal(
                vec![EditOp::Drop {
                    mid: "calls".into(),
                    part: Some("2".into()),
                }],
                &[("calls".into(), "2".into())],
            )
            .unwrap();
        session.accept(view.clone());
        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
        assert_eq!(
            sizes(&mut session),
            [live(1500, 10), ("dropped".into(), 0, 0), live(200, 8)]
        );
    }

    impl Session {
        pub(crate) fn app_sample_snapshot() -> Snapshot {
            let mut session = Self::app_sample_session();
            let _ = session.app_update();
            session.app_materialize()
        }

        pub(crate) fn app_historian_sample_snapshot(failures_since_success: u64) -> Snapshot {
            let mut session = Self::app_sample_session();
            session.summaries.edit()[0].created_at = 1_699_999_900_000;
            session.app.failures = 3;
            session.app.failures_since_success = failures_since_success;
            session.app.last_error = Some("summary timed out".into());
            session.app.last_error_at_ms = Some(if failures_since_success == 0 {
                1_699_999_800_000
            } else {
                1_699_999_950_000
            });
            let _ = session.app_update();
            session.app_materialize()
        }

        /// The session the app-read samples show, before its first update.
        pub(crate) fn app_sample_session() -> Session {
            use cortexkit_role_compaction::{
                part::Part,
                read::{Entry, Role, StepUsage},
                rules::{EditCost, ProviderRules, SignedParts},
                setup::ModelRef,
            };
            let route = Route {
                session: SessionRef::new("thalamus-harness", "opencode2", "s"),
                project: None,
                workdir: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            };
            let request = SetupRequest::new(
                crate::catalog::Preset::Head.as_str(),
                ModelRef::new("provider", "model"),
                100000,
                1000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            );
            let mut session = Session::new(
                &route,
                &request,
                crate::preset::features(crate::catalog::Preset::Head.as_str()).unwrap(),
                None,
            );
            let mut entries = Vec::new();
            for (ordinal, text) in [(1, "Earlier work"), (2, "Queued text"), (3, "Dropped text")] {
                let mut part = Part::new("p", PartBody::Text { text: text.into() });
                part.tag = Some(ordinal);
                let mut entry = Entry::new(
                    ordinal,
                    format!("m{ordinal}"),
                    if ordinal == 1 || ordinal == 3 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    ordinal * 10,
                    vec![part],
                );
                if ordinal == 2 {
                    let mut tool: Part = serde_json::from_value(json!({
                        "id":"tool", "kind":"tool", "call_id":"c", "name":"read",
                        "input":{"path":"source.rs"}, "status":"completed", "digest":"d", "output_bytes":4000
                    })).unwrap();
                    tool.tokens =
                        Some(cortexkit_role_compaction::tokens::PartTokens::tool(12, 700));
                    entry.parts.push(tool);
                    entry.parts.extend([
                        Part::new(
                            "reasoning-a",
                            PartBody::Reasoning {
                                text: None,
                                text_bytes: Some(4),
                            },
                        ),
                        Part::new(
                            "reasoning-b",
                            PartBody::Reasoning {
                                text: None,
                                text_bytes: Some(8),
                            },
                        ),
                    ]);
                    entry.reasoning_tokens = Some(
                        cortexkit_role_compaction::tokens::ReasoningTokens::new(1_001, true),
                    );
                }
                if ordinal == 3 {
                    entry.notice = Some(
                        serde_json::from_value(json!({
                            "sender":"prefrontal", "template":"worker_result"
                        }))
                        .unwrap(),
                    );
                    let mut usage = StepUsage::default();
                    usage.prompt_tokens = Some(80);
                    entry.usage = Some(usage);
                }
                entries.push(entry);
            }
            // Two relayed messages after the dropped notice: `m4` is another
            // agent's brief with no notice mark, and `m5` is core's notice
            // relaying one agent's post. Neither is the person's message.
            for (ordinal, text, notice, agent) in [
                (4, "Rerun the cost check", false, ("agent_brief", "BROCA")),
                (5, "Pair confirmed", true, ("agent_post", "SUBC")),
            ] {
                let mut part = Part::new("p", PartBody::Text { text: text.into() });
                part.tag = Some(ordinal);
                let mut entry = Entry::new(
                    ordinal,
                    format!("m{ordinal}"),
                    Role::User,
                    ordinal * 10,
                    vec![part],
                );
                if notice {
                    entry.notice = Some(
                        serde_json::from_value(json!({
                            "sender":"prefrontal", "template":"room_post"
                        }))
                        .unwrap(),
                    );
                }
                entry.speaks_for = Some(
                    serde_json::from_value(json!({"agent_id": agent.0, "name": agent.1})).unwrap(),
                );
                entries.push(entry);
            }
            session.index.extend_counted(entries, Some("claude-v5/1"));
            session.surface_tokens = (
                Some(cortexkit_role_compaction::tokens::SurfaceTokens::new(
                    120, true,
                )),
                None,
            );
            session.queued.insert(("m2".into(), "p".into()));
            session.app.stamps.insert(("m2".into(), "p".into()), 123);
            session.conditions.last_prompt_tokens = Some(80);
            session.notes.notice(
                Some(cortexkit_role_compaction::tokens::SurfaceTokens::new(
                    11, true,
                )),
                Some("claude-v5/1"),
            );
            session.notes.notice(
                Some(cortexkit_role_compaction::tokens::SurfaceTokens::new(
                    29, true,
                )),
                Some("claude-v5/1"),
            );
            // ck-mc would no longer drop the only part of the newest message,
            // but these samples are pinned byte for byte by the apps and only
            // show how a dropped part reads, so the view skips ck-mc's checks.
            let view = session.seal_unchecked(vec![EditOp::Drop {
                mid: "m3".into(),
                part: Some("p".into()),
            }]);
            session.accept(view.clone());
            session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
            session.app_decisions[0]["at_ms"] = json!(40);
            session.summaries.push(StoredCompartment {
                sequence: 1,
                start_message: 1,
                end_message: 1,
                start_message_id: "m1".into(),
                end_message_id: "m1".into(),
                title: "Earlier work".into(),
                content: "A summary".into(),
                p1: Some("detail".into()),
                p2: Some("short".into()),
                p3: Some("tiny".into()),
                p4: Some("cue".into()),
                importance: 70,
                created_at: 40,
                ..Default::default()
            });
            let inputs = crate::summary::head::Inputs {
                counter: crate::count::Counter::for_model(Some("provider/model")),
                summaries: &session.summary_rows().unwrap(),
                docs: "<project-docs>Project layout</project-docs>",
                rows: &[],
                classes: &std::collections::HashMap::new(),
                categories: crate::memory_categories::Categories::bundled(),
                guide_at: None,
                now_ms: 0,
                gone: &[],
                history_budget_tokens: 1000,
                history_local_budget_tokens: 1000,
                memory_budget_tokens: 1000,
                profile_budget_tokens: 1000,
            };
            let baseline = crate::summary::head::fold(&inputs, None);
            let (m1, next, _) = crate::summary::head::delta(&baseline, &inputs);
            let ops = crate::summary::head::head_ops(&next.m0, &m1, None);
            session.next_baseline = Some(next.into());
            // It carries the drop above, so it skips the checks too.
            let view = session.seal_unchecked(ops);
            session.accept(view.clone());
            session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
            session.app_decisions[1]["at_ms"] = json!(40);
            session
        }

        /// A session of its own whose one assistant message made two tool
        /// calls: the agent stamped the `read` call with `ctx_reduce`, which
        /// queues it to be dropped, and kept the `grep` call. The phone's
        /// `context.states` samples read it to show a stamped and an
        /// unstamped tool call with their token counts. The shared sample
        /// session above has no stamped tool call, and adding one there
        /// would change every sample already read from it.
        pub(crate) fn app_sample_tool_calls_snapshot() -> Snapshot {
            use cortexkit_role_compaction::{
                part::Part,
                read::{Entry, Role},
                rules::{EditCost, ProviderRules, SignedParts},
                setup::ModelRef,
                tokens::PartTokens,
            };
            let route = Route {
                session: SessionRef::new("thalamus-harness", "opencode2", "s-tools"),
                project: None,
                workdir: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            };
            let request = SetupRequest::new(
                crate::catalog::Preset::Head.as_str(),
                ModelRef::new("provider", "model"),
                100000,
                1000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            );
            let mut session = Session::new(
                &route,
                &request,
                crate::preset::features(crate::catalog::Preset::Head.as_str()).unwrap(),
                None,
            );
            let mut calls = Vec::new();
            for (tag, id, name, input, output_bytes, tokens) in [
                (
                    1,
                    "call-read",
                    "read",
                    json!({"path": "src/lib.rs"}),
                    6000,
                    PartTokens::tool(10, 1500),
                ),
                (
                    2,
                    "call-grep",
                    "grep",
                    json!({"pattern": "fn failing"}),
                    800,
                    PartTokens::tool(8, 200),
                ),
            ] {
                let mut call: Part = serde_json::from_value(json!({
                    "id": id, "kind": "tool", "call_id": format!("c-{name}"), "name": name,
                    "input": input, "status": "completed", "digest": format!("d-{name}"),
                    "output_bytes": output_bytes
                }))
                .unwrap();
                call.tag = Some(tag);
                call.tokens = Some(tokens);
                calls.push(call);
            }
            session.index.extend_counted(
                vec![Entry::new(1, "m1", Role::Assistant, 10, calls)],
                Some("claude-v5/1"),
            );
            let stamped = ("m1".to_owned(), "call-read".to_owned());
            session.queued.insert(stamped.clone());
            // A minute before the time every sample's envelope names.
            session.app.stamps.insert(stamped, 1_699_999_940_000);
            let _ = session.app_update();
            session.app_materialize()
        }

        /// A session whose one reply made three calls at once. `call_ids` are
        /// the ids its runner gives the parts of the calls, and `results` are
        /// the messages in which the runner stores their results: they carry
        /// no parts, because a call's part holds its result. The agent
        /// stamped the second call.
        pub(crate) fn app_sample_calls(
            session: SessionRef,
            call_ids: [&str; 3],
            results: &[(&str, Role)],
        ) -> crate::app_read::Update {
            Self::three_calls(session, call_ids, results).app_update()
        }

        fn three_calls(session: SessionRef, call_ids: [&str; 3], results: &[(&str, Role)]) -> Self {
            use cortexkit_role_compaction::tokens::PartTokens;
            let route = Route {
                session,
                project: None,
                workdir: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            };
            let preset = crate::catalog::Preset::Head.as_str();
            let setup = SetupRequest::new(
                preset,
                ModelRef::new("provider", "model"),
                100_000,
                1000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            );
            let mut session = Session::new(
                &route,
                &setup,
                crate::preset::features(preset).unwrap(),
                None,
            );
            session.index_ready = true;
            let mut text = Part::new(
                "0",
                PartBody::Text {
                    text: "I look at three files.".into(),
                },
            );
            text.tag = Some(1);
            text.tokens = Some(PartTokens::count(7));
            let mut parts = vec![text];
            for (at, (id, (name, input, result))) in (2..).zip(call_ids.into_iter().zip([
                ("read", 10, 1500),
                ("read", 11, 900),
                ("grep", 8, 200),
            ])) {
                let mut call: Part = serde_json::from_value(json!({
                    "id": id, "kind": "tool", "call_id": id, "name": name, "input": {"n": at},
                    "status": "completed", "digest": format!("d-{at}"), "output_bytes": 4 * result
                }))
                .unwrap();
                call.tag = Some(at);
                call.tokens = Some(PartTokens::tool(input, result));
                parts.push(call);
            }
            let mut entries = vec![Entry::new(1, "calls", Role::Assistant, 10, parts)];
            for (at, (mid, role)) in (2..).zip(results) {
                entries.push(Entry::new(at, *mid, role.clone(), 10 * at, vec![]));
            }
            session.index.extend_counted(entries, Some("claude-v5/1"));
            let stamped = ("calls".to_owned(), call_ids[1].to_owned());
            session.queued.insert(stamped.clone());
            session.app.stamps.insert(stamped, 1_699_999_940_000);
            session
        }

        pub(crate) fn app_sample_not_sent() -> (crate::app_read::Update, rusqlite::Connection) {
            // Keep the runner's cut reply and replace the failed retry with a
            // completed reply so the readers can contrast the two.
            let born: serde_json::Value = serde_json::from_str(include_str!(
                "../../testdata/omitted-parts/omitted-parts-born.json"
            ))
            .unwrap();
            let mut entries: Vec<Entry> = serde_json::from_value(born["entries"].clone()).unwrap();
            let retry = entries.pop().unwrap();
            let mut text = Part::new(
                "answer",
                PartBody::Text {
                    text: "The example contains one line.".into(),
                },
            );
            text.tag = Some(9);
            // A runner count lets the row and the breakdown use the same
            // count for the ordinary reply instead of separate estimates.
            text.tokens = Some(cortexkit_role_compaction::tokens::PartTokens::count(6));
            entries.push(Entry::new(
                retry.ordinal,
                "completed-reply",
                Role::Assistant,
                retry.written_at,
                vec![text],
            ));

            let route = Route {
                session: SessionRef::new("thalamus-harness", "opencode2", "s-not-sent"),
                project: None,
                workdir: None,
                paying_agent: None,
                chat_scope: None,
                agent_id: None,
            };
            let preset = crate::catalog::Preset::Worker.as_str();
            let setup = SetupRequest::new(
                preset,
                ModelRef::new("provider", "model"),
                100_000,
                1000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            );
            let mut session = Session::new(
                &route,
                &setup,
                crate::preset::features(preset).unwrap(),
                None,
            );
            session.index_ready = true;
            let mut conn = ContextDb::fresh_in_memory();
            crate::search::messages::index(
                &mut conn,
                &route.session.harness,
                &route.session.session,
                &entries,
            )
            .unwrap();
            session.index.extend_counted(entries, Some("o200k/1"));
            (session.app_update(), conn)
        }

        /// Decision records for the app-read samples, made through the
        /// paths a session takes: one for each cause a build names and each
        /// status a view reaches, and one with a cause the apps don't know
        /// yet. Their times are pinned, a minute apart up to `newest_at_ms`,
        /// so the samples don't change.
        pub(crate) fn app_sample_decisions(newest_at_ms: u64) -> Vec<Value> {
            let mut session = session();
            let offer = |session: &mut Session, cause: &str| {
                session.app_cause = cause.into();
                let view = session.seal_unchecked(vec![]);
                session.accept(view.clone());
                view
            };
            let apply = |session: &mut Session, view: View| {
                session
                    .settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
            };
            let view = offer(&mut session, "over_limit");
            apply(&mut session, view);
            let view = offer(&mut session, "explicit_flush");
            apply(&mut session, view);
            let view = offer(&mut session, "cache_lost");
            session.app_view_status(view.version, "accepted");
            let view = offer(&mut session, "history_changed");
            session.roll_back(view.version, true, None);
            let view = offer(&mut session, "history_refresh");
            session.roll_back(view.version, false, None);
            offer(&mut session, "execute");
            let view = offer(&mut session, "some_future_cause");
            session.app_view_status(view.version, "accepted");
            let count = session.app_decisions.len() as u64;
            for (at, record) in session.app_decisions.iter_mut().enumerate() {
                record["at_ms"] = json!(newest_at_ms - (count - 1 - at as u64) * 60_000);
            }
            session.app_decisions.clone()
        }
    }

    /// The breakdown scales to the usable window, the model's window less
    /// the output reserve, as the standalone plugin reports it; and it shows
    /// the runner's own counts of its system text and tool definitions.
    #[test]
    fn breakdown_uses_the_usable_window_and_the_runners_surface_counts() {
        let mut session = session();
        session.conditions.last_prompt_tokens = Some(500);
        let unknown = session.app_snapshot().breakdown;
        assert_eq!(unknown["context_window"]["tokens"], json!(100000 - 1000));
        assert_eq!(unknown["parts"][0]["tokens"], Value::Null);
        assert_eq!(unknown["parts"][1]["tokens"], Value::Null);

        session.surface_tokens = (
            Some(cortexkit_role_compaction::tokens::SurfaceTokens::new(
                120, true,
            )),
            Some(cortexkit_role_compaction::tokens::SurfaceTokens::new(
                80, false,
            )),
        );
        session.conditions.last_prompt_tokens = Some(501);
        session.threshold = (75.0, "user_percentage");
        let snapshot = session.app_snapshot();
        assert_eq!(
            snapshot.meta["execute_threshold"],
            json!({"percentage":75.0,"tokens":74250,"source":"user_percentage"})
        );
        let counted = snapshot.breakdown;
        assert_eq!(
            counted["parts"][0],
            json!({"part":"system_prompt","tokens":120,"estimate":false})
        );
        assert_eq!(
            counted["parts"][1],
            json!({"part":"tool_definitions","tokens":80,"estimate":true})
        );
    }

    fn session() -> Session {
        let route = Route {
            session: SessionRef::new("runner", "test", "incremental"),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        let setup = SetupRequest::new(
            crate::catalog::Preset::Head.as_str(),
            ModelRef::new("provider", "model"),
            100000,
            1000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        let mut session = Session::new(
            &route,
            &setup,
            crate::preset::features(crate::catalog::Preset::Head.as_str()).unwrap(),
            None,
        );
        session.index.extend((1..=200).map(|ordinal| {
            Entry::new(
                ordinal,
                format!("m{ordinal}"),
                Role::Assistant,
                ordinal,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "small text".into(),
                    },
                )],
            )
        }));
        session
    }

    #[test]
    fn head_read_tracks_confirmation_rollback_and_no_view_steps_without_copies() {
        let mut session = session();
        let baseline = Arc::new(Baseline {
            m0: "<session-history></session-history>".into(),
            ..Default::default()
        });
        session.next_baseline = Some(baseline.clone());
        let ops = crate::summary::head::head_ops(&baseline.m0,"<session-history-since>(no new content since last materialization)</session-history-since>",None);
        let view = session.seal_unchecked(ops);
        session.accept(view.clone());
        let offered = session.app_projection.head_read.offered.clone().unwrap();
        assert!(session.app_projection.head_read.confirmed.is_none());
        for _ in 0..10 {
            let update = session.app_update();
            assert!(Arc::ptr_eq(update.head.offered.as_ref().unwrap(), &offered));
        }
        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
        assert!(Arc::ptr_eq(
            session.app_projection.head_read.confirmed.as_ref().unwrap(),
            &offered
        ));
        let later = session.seal_unchecked(vec![]);
        session.accept(later.clone());
        for _ in 0..10 {
            session.settle_unconfirmed(
                Some(&AppliedView::new(view.version, view.checksum.clone())),
                &[],
            );
            assert!(Arc::ptr_eq(
                session.app_projection.head_read.confirmed.as_ref().unwrap(),
                &offered
            ));
        }
        assert_ne!(
            session
                .app_projection
                .head_read
                .offered
                .as_ref()
                .unwrap()
                .version,
            view.version
        );
        session.ride_undelivered(later.version);
        assert!(session.app_projection.head_read.offered.is_none());
        assert!(Arc::ptr_eq(
            session.app_projection.head_read.confirmed.as_ref().unwrap(),
            &offered
        ));
    }

    #[tokio::test]
    async fn app_read_refreshes_changed_rows_in_the_saved_snapshot_after_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap());
        let app = crate::app_read::AppRead::new(Some(store.path.clone()), None);
        let mut session = session();
        session.index_ready = true;
        session.set_store(Some(store.clone()));
        session.publish_app(&app, true);
        session.index.extend([Entry::new(
            201,
            "m201",
            Role::Assistant,
            201,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "newer row".into(),
                },
            )],
        )]);
        session.publish_app(&app, false);
        assert_eq!(
            store.take_app_writes().1,
            1,
            "no immediate full snapshot on a notice"
        );
        session.app_age_snapshot();
        session.publish_app(&app, false);
        let reloaded = crate::app_read::AppRead::new(Some(store.path.clone()), None);
        let reply = reloaded
            .read(
                "context.states",
                json!({"session":session.key,"message_ids":["m201"]}),
            )
            .await
            .unwrap();
        assert_eq!(reply["messages"][0]["state"], "raw");
    }

    #[tokio::test]
    async fn app_read_dirty_checkpoint_writes_only_changed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Arc::new(crate::store::Store::open(&path).unwrap());
        let app = crate::app_read::AppRead::new(Some(path.clone()), None);
        let mut session = session();
        session.index_ready = true;
        session.summaries.push(StoredCompartment {
            sequence: 1,
            start_message: 1,
            end_message: 10,
            content: "unchanged summary".into(),
            ..Default::default()
        });
        session.set_store(Some(store));
        session.publish_app(&app, true);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE checkpoint_events(table_name TEXT);")
            .unwrap();
        let tables: Vec<String> = conn.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name IN ('app_read_headers','app_read_messages','app_read_summaries','app_read_snapshots')").unwrap().query_map([],|row|row.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
        for table in tables {
            for op in ["INSERT", "UPDATE", "DELETE"] {
                conn.execute_batch(&format!("CREATE TRIGGER observe_{table}_{op} AFTER {op} ON {table} BEGIN INSERT INTO checkpoint_events VALUES('{table}'); END;")).unwrap();
            }
        }
        session
            .index
            .extend([Entry::new(201, "m201", Role::Assistant, 201, vec![])]);
        session.publish_app(&app, false);
        assert_eq!(
            conn.query_row("SELECT count(*) FROM checkpoint_events", [], |row| {
                crate::store::read_unsigned::<u64>(row, 0)
            })
            .unwrap(),
            0
        );
        session.app_age_snapshot();
        session.publish_app(&app, false);
        let events: Vec<(String,u64)> = conn.prepare("SELECT table_name,count(*) FROM checkpoint_events GROUP BY table_name ORDER BY table_name").unwrap().query_map([],|row|Ok((row.get(0)?,crate::store::read_unsigned(row, 1)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(
            events,
            vec![
                ("app_read_headers".into(), 1),
                ("app_read_messages".into(), 1)
            ]
        );

        // A busy writer must not acknowledge pending rows. The next
        // checkpoint retries the complete delta, including intervening
        // updates. A summary change in between adds nothing to it: the
        // checkpoint holds no summaries, which the app reads take from
        // `mc.db`.
        session
            .index
            .extend([Entry::new(202, "m202", Role::Assistant, 202, vec![])]);
        session.summaries.edit()[0].content = "updated summary".into();
        session.app_projection.summaries_dirty = true;
        session.app_age_snapshot();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        session.publish_app(&app, false);
        conn.execute_batch("ROLLBACK;").unwrap();
        session
            .index
            .extend([Entry::new(203, "m203", Role::Assistant, 203, vec![])]);
        session.publish_app(&app, false);
        let reloaded = crate::app_read::AppRead::new(Some(path), None);
        let reply = reloaded
            .read(
                "context.states",
                json!({"session":session.key,"message_ids":["m201","m202","m203"]}),
            )
            .await
            .unwrap();
        for row in reply["messages"].as_array().unwrap() {
            assert_eq!(row["state"], "raw");
        }
        let summaries: u64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'app_read_summaries'",
                [],
                |row| crate::store::read_unsigned(row, 0),
            )
            .unwrap();
        assert_eq!(summaries, 0);
    }

    /// Third-Party Harnesses named an older message like a newer one with the
    /// same words until it was repaired. A chat's saved names have to follow
    /// at its next start, also when that start lets the message go at once.
    #[tokio::test]
    async fn a_message_that_the_runner_names_otherwise_after_a_restart_is_saved_under_that_name() {
        for cut_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sessions.db");
            let store = Arc::new(crate::store::Store::open(&path).unwrap());
            let conn = rusqlite::Connection::open(&path).unwrap();
            let saved = |ordinal: u64| {
                conn.prepare("SELECT message_id FROM app_read_message_index WHERE ordinal=?1")
                    .unwrap()
                    .query_map([ordinal as i64], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap()
            };
            let start = || {
                let mut session = session();
                session.index_ready = true;
                session.set_store(Some(store.clone()));
                session
            };
            let publish = |session: &mut Session| {
                let app = crate::app_read::AppRead::new(Some(path.clone()), None);
                session.publish_app(&app, true);
            };

            let mut before = start();
            let mut entries = before.index.entries().to_vec();
            entries[4].mid = "live".into();
            before.index = crate::index::Index::default();
            before.index.extend(entries);
            publish(&mut before);
            assert_eq!(saved(5), ["live"]);
            drop(before);

            let mut after = start();
            if !cut_first {
                publish(&mut after);
                assert_eq!(saved(5), ["m5"]);
            }
            after.cut = Some(100);
            let gone = after.index.prune_before(100);
            after.app_persist_cut(&gone);
            publish(&mut after);
            for (ordinal, mid) in after
                .store
                .as_ref()
                .unwrap()
                .message_numbers_after(&after.key, 0)
                .unwrap()
            {
                assert_eq!(mid, format!("m{ordinal}"));
            }
            assert_eq!(saved(5), ["m5"]);
            assert_eq!(saved(200), ["m200"]);
        }
    }

    #[tokio::test]
    async fn app_read_cut_and_revert_delete_checkpoint_rows_before_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Arc::new(crate::store::Store::open(&path).unwrap());
        let app = crate::app_read::AppRead::new(Some(path.clone()), None);
        let mut session = session();
        session.index_ready = true;
        session.set_store(Some(store));
        session.publish_app(&app, true);
        session.cut = Some(100);
        let gone = session.index.prune_before(100);
        session.app_persist_cut(&gone);
        session.publish_app(&app, false);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let ids = || {
            conn.prepare("SELECT message_id FROM app_read_messages ORDER BY ordinal")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            ids(),
            (100..=200).map(|n| format!("m{n}")).collect::<Vec<_>>()
        );
        let cut = crate::app_read::AppRead::new(Some(path.clone()), None);
        let reply = cut
            .read(
                "context.states",
                json!({"session":session.key,"message_ids":["m1","m99","m100","m200"]}),
            )
            .await
            .unwrap();
        assert_eq!(reply["messages"][0]["state"], "outside");
        assert_eq!(reply["messages"][1]["state"], "outside");
        assert_eq!(reply["messages"][2]["state"], "raw");
        assert_eq!(reply["messages"][2]["items"][0]["state"], "dropped");
        assert_eq!(reply["messages"][3]["state"], "raw");
        session.index.truncate(150);
        session.publish_app(&app, false);
        assert_eq!(
            ids(),
            (100..150).map(|n| format!("m{n}")).collect::<Vec<_>>()
        );
        let reverted = crate::app_read::AppRead::new(Some(path), None);
        let reply = reverted
            .read(
                "context.states",
                json!({"session":session.key,"message_ids":["m149","m150","m200"]}),
            )
            .await
            .unwrap();
        assert_eq!(reply["messages"][0]["state"], "raw");
        assert_eq!(reply["messages"][1]["state"], "outside");
        assert_eq!(reply["messages"][2]["state"], "outside");
    }

    /// The worker answers a reader that could not read the chat's saved rows
    /// with all of them, and saves them over the unreadable ones.
    #[tokio::test]
    async fn app_read_unreadable_rows_are_replaced_by_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Arc::new(crate::store::Store::open(&path).unwrap());
        let mut session = session();
        session.index_ready = true;
        session.set_store(Some(store));
        let first = crate::app_read::AppRead::new(Some(path.clone()), None);
        session.publish_app(&first, true);
        let params = json!({"session":session.key,"message_ids":["m1","m200","m201"]});
        let whole = first.read("context.states", params.clone()).await.unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE app_read_messages SET row = X'01' WHERE message_id = 'm1'",
            [],
        )
        .unwrap();

        // A reader that holds none of the chat's rows, as after an eviction.
        let app = crate::app_read::AppRead::new(Some(path.clone()), None);
        let entry = |ordinal: u64| {
            let mid = format!("m{ordinal}");
            Entry::new(ordinal, mid, Role::Assistant, ordinal, vec![])
        };
        session.index.extend([entry(201)]);
        session.publish_app(&app, false);
        let refused = app.read("context.states", params.clone()).await;
        assert_eq!(refused.unwrap_err().code, "store_unavailable");
        session.index.extend([entry(202)]);
        session.publish_app(&app, false);
        let read = app.read("context.states", params.clone()).await.unwrap();
        assert_eq!(read["messages"][0], whole["messages"][0]);
        assert_eq!(read["messages"][1], whole["messages"][1]);
        assert_eq!(read["messages"][2]["state"], "raw");
        // Only the update that was asked for holds every row.
        session.index.extend([entry(203)]);
        assert!(!app.wants_whole(&session.key));
        assert_eq!(session.app_update().rows.len(), 1);

        let restarted = crate::app_read::AppRead::new(Some(path), None);
        let saved = restarted.read("context.states", params).await.unwrap();
        assert_eq!(saved["messages"], read["messages"]);
    }

    /// Offering a view writes its one new decision row, and confirming it
    /// updates that row; neither rewrites the session's other records, and a
    /// pass with no decision change writes none. A write the store refuses
    /// is made by the next pass.
    #[tokio::test]
    async fn offering_a_view_inserts_its_decision_row_and_confirming_it_updates_only_that_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.db");
        let store = Arc::new(crate::store::Store::open(&path).unwrap());
        let app = crate::app_read::AppRead::new(Some(path.clone()), None);
        let mut session = session();
        session.index_ready = true;
        session.set_store(Some(store.clone()));
        // Earlier views, so a rewrite of the session's records would touch
        // more than one row.
        for _ in 0..3 {
            let view = session.seal_unchecked(vec![]);
            session.accept(view.clone());
            session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
        }
        session.publish_app(&app, true);
        assert_eq!(store.take_decision_writes(), (3, 0));
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE decision_events(op TEXT, version INTEGER);
             CREATE TRIGGER observe_insert AFTER INSERT ON view_decisions BEGIN INSERT INTO decision_events VALUES('insert', new.view_version); END;
             CREATE TRIGGER observe_update AFTER UPDATE ON view_decisions BEGIN INSERT INTO decision_events VALUES('update', new.view_version); END;
             CREATE TRIGGER observe_delete AFTER DELETE ON view_decisions BEGIN INSERT INTO decision_events VALUES('delete', old.view_version); END;",
        )
        .unwrap();
        let events = || -> Vec<(String, u64)> {
            conn.prepare("SELECT op, version FROM decision_events ORDER BY rowid")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get(0)?, crate::store::read_unsigned(row, 1)?))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };

        let view = session.seal_unchecked(vec![]);
        session.accept(view.clone());
        session.publish_app(&app, false);
        assert_eq!(events(), [("insert".into(), view.version)]);
        assert_eq!(store.take_decision_writes(), (1, 0));

        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
        session.publish_app(&app, false);
        assert_eq!(
            events(),
            [
                ("insert".into(), view.version),
                ("update".into(), view.version)
            ]
        );
        assert_eq!(store.take_decision_writes(), (0, 1));
        session.publish_app(&app, false);
        assert_eq!(events().len(), 2, "no decision changed, so none is written");
        assert_eq!(store.take_decision_writes(), (0, 0));
        let stored = store.app_decisions(&session.key);
        assert_eq!(stored.len(), 4);
        assert_eq!(stored[3]["view_version"], view.version);
        assert_eq!(stored[3]["status"], "applied");

        // A busy store refuses the write; the next pass makes it.
        let next = session.seal_unchecked(vec![]);
        session.accept(next.clone());
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        session.publish_app(&app, false);
        conn.execute_batch("ROLLBACK;").unwrap();
        assert_eq!(events().len(), 2);
        session.publish_app(&app, false);
        assert_eq!(events()[2], ("insert".into(), next.version));
        assert_eq!(events().len(), 3);
    }

    #[test]
    fn app_read_items_use_runner_tool_output_not_input() {
        let mut session = session();
        let mut part: Part = serde_json::from_value(json!({
            "id":"tool", "kind":"tool", "call_id":"c", "name":"read",
            "input":{"path":"source.rs"}, "status":"completed", "digest":"d", "output_bytes":4000
        }))
        .unwrap();
        part.tokens = Some(cortexkit_role_compaction::tokens::PartTokens::tool(12, 700));
        session.index.extend_counted(
            [Entry::new(
                201,
                "tool-message",
                Role::Assistant,
                201,
                vec![part],
            )],
            Some("claude-v5/1"),
        );
        assert_eq!(
            session.app_snapshot().messages["tool-message"].row["items"],
            json!([
                {"part_ref":{"part_key":"tool"}, "kind":"tool", "tool":"read", "tokens":700, "call_tokens":12, "source":"runner", "state":"live"}
            ])
        );
    }

    #[test]
    fn app_read_items_count_text_with_the_models_tokenizer() {
        let mut session = session();
        session.conditions.model = ModelRef::new("anthropic", "claude-opus-5-5");
        let text = "Read the source; preserve the cached prefix. ".repeat(30);
        session.index.extend([Entry::new(
            201,
            "text-message",
            Role::User,
            201,
            vec![Part::new(
                "text",
                PartBody::Text {
                    text: text.clone().into(),
                },
            )],
        )]);
        let tokens = cortexkit_tokens::count(cortexkit_tokens::Family::ClaudeV5, &text).unwrap();
        assert_ne!(tokens, crate::tokens::bytes(text.len() as u64));
        assert_eq!(
            session.app_snapshot().messages["text-message"].row["items"][0],
            json!(
                {"part_ref":{"part_key":"text"}, "kind":"text", "tokens":tokens, "source":"counted", "state":"live", "origin":{"kind":"person"}}
            )
        );
        assert!(
            session.app_update().rows.is_empty(),
            "unchanged parts reuse their counts"
        );
    }

    #[test]
    fn speaks_for_origins_preserve_notice_shape_and_backfill_person_totals() {
        let mut session = session();
        let mut brief = Entry::new(
            201,
            "brief",
            Role::User,
            201,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "person words".into(),
                },
            )],
        );
        let mut notice = Entry::new(
            202,
            "notice",
            Role::User,
            202,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "person words".into(),
                },
            )],
        )
        .with_notice(cortexkit_role_compaction::read::NoticeOrigin::new(
            "prefrontal",
        ));
        session.index.extend([brief.clone(), notice.clone()]);
        session.app_snapshot();
        let agent = json!({"agent_id":"peer", "name":"Mason"});
        brief.speaks_for = Some(serde_json::from_value(agent.clone()).unwrap());
        notice.speaks_for = brief.speaks_for.clone();
        session.index.extend([brief, notice]);
        let snapshot = session.app_snapshot();
        assert_eq!(
            snapshot.messages["brief"].row["items"][0]["origin"],
            json!({"kind":"agent", "agent_id":"peer", "name":"Mason"})
        );
        assert_eq!(
            snapshot.messages["notice"].row["items"][0]["origin"],
            json!({"kind":"notice", "sender":"prefrontal", "speaks_for":agent})
        );
        for (category, expected) in [("user_messages", 0), ("notices", 6)] {
            let part = snapshot.breakdown["parts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|part| part["part"] == category)
                .unwrap();
            assert_eq!(part["tokens"], expected);
        }
        let mut unnamed = session.index.at(201).unwrap().clone();
        unnamed.ordinal = 203;
        unnamed.mid = "unnamed".into();
        unnamed.speaks_for.as_mut().unwrap().name = None;
        session.index.extend([unnamed]);
        assert_eq!(
            session.app_snapshot().messages["unnamed"].row["items"][0]["origin"],
            json!({"kind":"agent", "agent_id":"peer"})
        );
    }

    #[test]
    fn app_read_user_text_origins_split_person_and_notice_totals() {
        let mut session = session();
        let before = session.app_snapshot();
        let raw = before.breakdown["parts"][6]["tokens"].as_u64().unwrap();
        let person = Entry::new(
            201,
            "person",
            Role::User,
            201,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "person words".into(),
                },
            )],
        );
        let mut notice = Entry::new(
            202,
            "notice",
            Role::User,
            202,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "worker result text".into(),
                },
            )],
        );
        notice.notice = Some(
            serde_json::from_value(json!({
                "sender":"worker-7", "template":"worker_result"
            }))
            .unwrap(),
        );
        session.index.extend([person, notice]);
        let snapshot = session.app_snapshot();
        assert_eq!(
            snapshot.messages["person"].row["items"][0]["origin"],
            json!({"kind":"person"})
        );
        assert_eq!(
            snapshot.messages["notice"].row["items"][0]["origin"],
            json!({"kind":"notice","sender":"worker-7"})
        );
        assert!(snapshot.messages["m1"].row["items"][0]
            .get("origin")
            .is_none());
        let category = |name| {
            snapshot.breakdown["parts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|part| part["part"] == name)
                .unwrap()["tokens"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(category("history_raw"), raw);
        assert_eq!(category("user_messages"), 3);
        assert_eq!(category("notices"), 5);
        assert_eq!(
            snapshot.breakdown["last_user_message_in_history_raw"],
            false
        );
        assert!(session.app_update().rows.is_empty());
        session.index.truncate(201);
        let snapshot = session.app_snapshot();
        let notices = snapshot.breakdown["parts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|part| part["part"] == "notices")
            .unwrap();
        assert_eq!(notices["tokens"], 0);
    }

    #[test]
    fn app_read_user_text_categories_preserve_sources_through_removal() {
        let mut session = session();
        let person = Entry::new(
            201,
            "person",
            Role::User,
            201,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "person words".into(),
                },
            )],
        );
        let mut notice = Entry::new(
            202,
            "notice",
            Role::User,
            202,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "runner measured notice".into(),
                },
            )],
        );
        notice.parts[0].tokens = Some(cortexkit_role_compaction::tokens::PartTokens::count(10_000));
        notice.notice = Some(
            serde_json::from_value(json!({
                "sender":"worker-7", "template":"worker_result"
            }))
            .unwrap(),
        );
        session
            .index
            .extend_counted([person, notice], Some("claude-v5/1"));
        let snapshot = session.app_snapshot();
        let category = |snapshot: &crate::app_read::Rendered, name| {
            snapshot.breakdown["parts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|part| part["part"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(
            category(&snapshot, "user_messages"),
            json!({
                "part":"user_messages", "tokens":3, "estimate":false
            })
        );
        assert_eq!(
            category(&snapshot, "notices"),
            json!({
                "part":"notices", "tokens":10_000, "estimate":false
            })
        );
        assert_eq!(
            snapshot.messages["notice"].row["items"][0]["source"],
            "runner"
        );
        assert_eq!(snapshot.breakdown["estimation_source"], "runner");
        session.index.truncate(201);
        let snapshot = session.app_snapshot();
        assert_eq!(
            category(&snapshot, "notices"),
            json!({
                "part":"notices", "tokens":0, "estimate":false
            })
        );
        assert_eq!(snapshot.breakdown["estimation_source"], "counted");
    }

    /// A new index that holds the same transcript makes every row again. No
    /// sum may count the rows of the index before it as well.
    #[test]
    fn app_read_a_new_index_with_the_same_messages_keeps_every_total() {
        let mut session = session();
        let text = |words: &str| {
            let text = words.into();
            vec![Part::new("p", PartBody::Text { text })]
        };
        let person = Entry::new(201, "person", Role::User, 201, text("person words"));
        let mut notice = Entry::new(202, "notice", Role::User, 202, text("a worker's result"));
        notice.notice = Some(
            serde_json::from_value(json!({"sender":"worker-7", "template":"worker_result"}))
                .unwrap(),
        );
        session.index.extend([person, notice]);
        let before = session.app_snapshot();
        let tokens = |part: &str| {
            let parts = before.breakdown["parts"].as_array().unwrap();
            let part = parts.iter().find(|row| row["part"] == part).unwrap();
            part["tokens"].as_u64().unwrap()
        };
        assert!(tokens("user_messages") > 0 && tokens("notices") > 0);
        for _ in 0..2 {
            let entries = session.index.entries().to_vec();
            session.index = crate::index::Index::starting_at(1);
            session.index.extend(entries);
            let after = session.app_snapshot();
            assert_eq!(after.breakdown, before.breakdown);
            assert_eq!(after.meta, before.meta);
        }
    }

    #[test]
    fn app_read_items_count_dropped_placeholders_and_whole_removals() {
        let mut session = session();
        session.conditions.model = ModelRef::new("anthropic", "claude-opus-5-5");
        let mut part = Part::new(
            "p",
            PartBody::Text {
                text: "original output ".repeat(100).into(),
            },
        );
        part.tag = Some(201);
        session
            .index
            .extend([Entry::new(201, "m201", Role::Assistant, 201, vec![part])]);
        session.app_update();
        let view = session
            .seal(
                vec![EditOp::Replace {
                    mid: "m201".into(),
                    part: "p".into(),
                    field: "text".into(),
                    value: json!("[dropped §201§]"),
                    expect: session.index.at(201).unwrap().parts[0].digest.clone(),
                }],
                &[],
            )
            .unwrap();
        session.accept(view.clone());
        session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
        let item = session.app_snapshot().messages["m201"].row["items"][0].clone();
        assert_eq!(item["state"], "dropped");
        assert_eq!(item["source"], "counted");
        assert_eq!(
            item["tokens"],
            cortexkit_tokens::count(cortexkit_tokens::Family::ClaudeV5, "[dropped §201§]").unwrap()
        );
        let view = session
            .seal(
                vec![EditOp::Drop {
                    mid: "m3".into(),
                    part: Some("p".into()),
                }],
                &[],
            )
            .unwrap();
        session.accept(view.clone());
        session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
        assert_eq!(
            session.app_snapshot().messages["m3"].row["items"][0]["tokens"],
            0
        );
    }

    #[test]
    fn app_read_summary_items_count_each_rendered_tier_with_the_model_tokenizer() {
        use crate::summary::{head, render};
        let mut session = session();
        session.conditions.model = ModelRef::new("anthropic", "claude-opus-5-5");
        let summaries: Vec<_> = (1..=4)
            .map(|sequence| StoredCompartment {
                sequence,
                start_message: sequence * 10,
                end_message: sequence * 10 + 9,
                title: format!("Work {sequence}"),
                content: "Fallback".into(),
                p1: Some("Detailed decisions and source review. ".repeat(100).into()),
                p2: Some("Shorter decisions. ".repeat(20)),
                p3: Some("Brief decisions.".into()),
                p4: Some("Cue".into()),
                importance: 50,
                legacy: i32::from(sequence == 1),
                ..Default::default()
            })
            .collect();
        let mut inputs = head::Inputs {
            counter: crate::count::Counter::for_model(Some("anthropic/claude-opus-5-5")),
            summaries: &summaries[..3],
            docs: "",
            rows: &[],
            classes: &std::collections::HashMap::new(),
            categories: crate::memory_categories::Categories::bundled(),
            guide_at: None,
            now_ms: 0,
            gone: &[],
            history_budget_tokens: 10000,
            history_local_budget_tokens: 10000,
            memory_budget_tokens: 1000,
            profile_budget_tokens: 1000,
        };
        let baseline = head::fold(&inputs, None);
        inputs.summaries = &summaries;
        let (m1, next, _) = head::delta(&baseline, &inputs);
        let ops = head::head_ops(&next.m0, &m1, None);
        session.next_baseline = Some(next.into());
        let view = session.seal(ops, &[]).unwrap();
        session.accept(view.clone());
        session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
        let snapshot = session.app_snapshot();
        let items: Vec<_> = snapshot.breakdown.to_value()["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["item"] == "summary")
            .cloned()
            .collect();
        assert_eq!(items.len(), 4);
        assert!(items.iter().any(|item| item["tier"].as_u64().unwrap() > 1));
        for item in items {
            let id: usize = item["compartment_id"].as_str().unwrap().parse().unwrap();
            let text = render::render_compartment_at_tier(
                &render::DecayRenderCompartment::from(&summaries[id - 1]),
                item["tier"].as_u64().unwrap() as u8,
            );
            let head: &str = if id == 4 { &m1 } else { &baseline.m0 };
            assert!(
                head.contains(&text),
                "attribution must describe the bytes actually rendered"
            );
            assert_eq!(
                item["tokens"],
                cortexkit_tokens::count(cortexkit_tokens::Family::ClaudeV5, &text).unwrap()
            );
            assert_eq!(item["source"], "counted");
        }
        assert!(session.app_update().rows.is_empty());
        assert_eq!(session.app_projection.head_rebuilds, 0);
        let mut old = serde_json::to_value(baseline).unwrap();
        old.as_object_mut().unwrap().remove("summary_items");
        assert!(serde_json::from_value::<head::Baseline>(old)
            .unwrap()
            .summary_items
            .is_empty());
    }

    #[test]
    fn app_read_updates_carry_only_changed_rows_summaries_and_decisions() {
        let mut session = session();
        let first = session.app_update();
        assert_eq!(first.rows.len(), 200);
        assert!(first.summaries_changed);
        let unchanged = session.app_update();
        assert!(unchanged.rows.is_empty());
        assert!(!unchanged.summaries_changed);
        assert!(unchanged.decisions.is_none());
        assert!(Arc::ptr_eq(&first.header, &unchanged.header));
        let mut completed = session.index.at(200).unwrap().clone();
        completed.completed_at = Some(123);
        session.index.extend([completed]);
        assert!(session.app_update().rows.is_empty());
        session.index.extend([Entry::new(
            201,
            "m201",
            Role::Assistant,
            201,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "new text".into(),
                },
            )],
        )]);
        let appended = session.app_update();
        assert_eq!(appended.rows.len(), 1);
        assert_eq!(appended.rows[0].0, "m201");
        assert!(!appended.summaries_changed);
        assert!(appended.decisions.is_none());
        session.queued.insert(("m2".into(), "p".into()));
        session.app.stamps.insert(("m2".into(), "p".into()), 42);
        session.app_projection.dirty.insert("m2".into());
        let stamp = session.app_update();
        assert_eq!(stamp.rows.len(), 1);
        assert_eq!(
            stamp.rows[0].1.row.to_value("m2")["stamped_parts"][0]["stamped_at_ms"],
            42
        );
        assert_eq!(stamp.header.meta["queued_stamp_count"], 1);
        let queued_tokens =
            stamp.rows[0].1.row.to_value("m2")["stamped_parts"][0]["size"]["tokens"].clone();
        assert!(queued_tokens.as_u64().is_some_and(|tokens| tokens > 0));
        assert_eq!(
            stamp.header.window.map(|counts| counts.queued_tokens),
            queued_tokens.as_u64()
        );
        assert!(!stamp.summaries_changed);
        session.summaries.push(StoredCompartment {
            sequence: 1,
            start_message: 1,
            end_message: 3,
            ..Default::default()
        });
        session.app_projection.summaries_dirty = true;
        let summary = session.app_update();
        assert!(summary.rows.is_empty());
        assert!(summary.summaries_changed);
        assert_eq!(summary.header.meta["queued_stamp_count"], 0);
        assert_eq!(
            summary.header.window.map(|counts| counts.queued_tokens),
            Some(0)
        );
    }

    /// The head's blocks are counted in the reading model's vocabulary, the
    /// one the head composer fills its budgets in, not at four bytes a
    /// token: on Claude that would show the summaries about a third low.
    #[test]
    fn breakdown_counts_the_head_with_the_models_tokenizer() {
        use cortexkit_role_compaction::view::{InsertAt, InsertedMessage};
        let mut session = session();
        session.conditions.model = ModelRef::new("anthropic", "claude-opus-5-5");
        let memory = format!(
            "<project-memory>{}</project-memory>",
            "Decided: the runner fixes a child's tools at its first send. ".repeat(200)
        );
        let history = format!(
            "<session-history>{}</session-history>",
            "Reviewed the move, merged the fix and placed the build on the Mac. ".repeat(400)
        );
        let text = format!("{memory}\n{history}");
        let head = EditOp::Insert {
            at: InsertAt::Start,
            message: InsertedMessage::new("m0", Role::User, vec![text.clone()]),
        };
        let view = session.seal(vec![head], &[]).unwrap();
        session.accept(view.clone());
        session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
        let parts = session.app_snapshot().breakdown["parts"].clone();
        let claude =
            |text: &str| cortexkit_tokens::count(cortexkit_tokens::Family::ClaudeV5, text).unwrap();
        assert_eq!(parts[2]["part"], "memory");
        assert_eq!(parts[2]["tokens"], json!(claude(&memory)));
        assert_eq!(parts[5]["part"], "history_summaries");
        assert_eq!(parts[5]["tokens"], json!(claude(&text) - claude(&memory)));
        assert_ne!(
            parts[5]["tokens"],
            json!(crate::tokens::bytes(history.len() as u64 + 1))
        );
    }

    #[test]
    fn app_read_reuses_an_unchanged_head_when_a_drop_view_is_applied() {
        use cortexkit_role_compaction::view::{InsertAt, InsertedMessage};
        let mut session = session();
        let head = EditOp::Insert {
            at: InsertAt::Start,
            message: InsertedMessage::new(
                "cached-head",
                Role::User,
                vec![format!(
                    "<project-docs>{}</project-docs>",
                    "stable docs ".repeat(10000)
                )],
            ),
        };
        let view = session.seal(vec![head], &[]).unwrap();
        session.accept(view.clone());
        session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
        session.app_update();
        assert_eq!(session.app_projection.head_rebuilds, 1);
        let view = session
            .seal(
                vec![EditOp::Drop {
                    mid: "m2".into(),
                    part: Some("p".into()),
                }],
                &[("m2".into(), "p".into())],
            )
            .unwrap();
        session.accept(view.clone());
        session.app_update();
        session.settle_unconfirmed(Some(&AppliedView::new(view.version, view.checksum)), &[]);
        let applied = session.app_update();
        assert_eq!(applied.rows.len(), 1);
        assert_eq!(
            applied.rows[0].1.row.to_value(&applied.rows[0].0)["state"],
            "dropped"
        );
        assert_eq!(session.app_projection.head_rebuilds, 0);
    }

    mod perf_tests {
        include!("perf_tests.rs");
    }

    mod reasoning_tests {
        include!("reasoning_tests.rs");
    }

    mod stretch_tests {
        include!("stretch_tests.rs");
    }
}
