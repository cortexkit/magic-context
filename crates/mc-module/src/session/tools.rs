//! The `ctx_*` tool calls and the `pre_user` hook.

use super::*;
use crate::config::ToolOptions;
use crate::dreamer::tasks::keeper::{gate, lines::Lines, proposals};
use std::fmt::Write as _;

#[cfg(test)]
use crate::tool_facts::{context, Collector};

struct ToolObservation<'a> {
    timing: &'a mut crate::tool_timing::ToolTiming,
    #[cfg(test)]
    facts: Option<&'a mut Collector>,
}

impl Session {
    /// A `ctx_*` tool call.
    pub async fn tool<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        name: &str,
        input: &Value,
    ) -> Result<String, String> {
        let mut timing = crate::tool_timing::ToolTiming::new(std::time::Instant::now());
        self.tool_timed(
            client,
            settings,
            name,
            input,
            ToolOptions {
                fork: false,
                dreamer: None,
            },
            &mut timing,
        )
        .await
    }

    /// [`Session::tool`] for a call carrying the tool-provider role's
    /// `fork_id`: a quick question a runner forked off this session.
    #[cfg(test)]
    pub async fn tool_on_fork<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        name: &str,
        input: &Value,
    ) -> Result<String, String> {
        let mut timing = crate::tool_timing::ToolTiming::new(std::time::Instant::now());
        self.tool_timed(
            client,
            settings,
            name,
            input,
            ToolOptions {
                fork: true,
                dreamer: None,
            },
            &mut timing,
        )
        .await
    }

    /// [`Session::tool`], stamping in `timing` the end of each step a
    /// `ctx_search` or `ctx_memory` call takes, for a slow call's log line
    /// ([`crate::tool_timing`]).
    ///
    /// `options.fork` is set for a call carrying the role's `fork_id`: a quick
    /// question a runner forked off this session. Only the tools the catalog
    /// marks read-only get one (the transport refuses the others), and such
    /// a call changes nothing the person, this session or another session
    /// can observe: `ctx_search` counts no memory retrieval. `ctx_expand`
    /// writes nothing but the cache of tag numbers the runner refused, which
    /// changes no answer (see the `ctx_expand` arm).
    pub(crate) async fn tool_timed<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        name: &str,
        input: &Value,
        options: ToolOptions<'_>,
        timing: &mut crate::tool_timing::ToolTiming,
    ) -> Result<String, String> {
        self.tool_timed_observed(
            client,
            settings,
            name,
            input,
            options,
            ToolObservation {
                timing,
                #[cfg(test)]
                facts: None,
            },
        )
        .await
    }

    async fn tool_timed_observed<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        name: &str,
        input: &Value,
        options: ToolOptions<'_>,
        mut observation: ToolObservation<'_>,
    ) -> Result<String, String> {
        let reply = self
            .tool_unbounded(client, settings, name, input, options, &mut observation)
            .await;
        #[cfg(test)]
        if let Some(facts) = observation.facts {
            let (body, is_error) = match reply {
                Ok(body) => (body, false),
                Err(body) => (body, true),
            };
            let (body, omitted) = crate::tool_output::bounded_with_cut(body);
            facts.retain_reply(omitted);
            return if is_error { Err(body) } else { Ok(body) };
        }
        reply
            .map(crate::tool_output::bounded)
            .map_err(crate::tool_output::bounded)
    }

    async fn tool_unbounded<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        name: &str,
        input: &Value,
        options: ToolOptions<'_>,
        observation: &mut ToolObservation<'_>,
    ) -> Result<String, String> {
        let timing = &mut *observation.timing;
        let fork = options.fork;
        if !self.tools_only && !self.index_ready && matches!(name, "ctx_reduce" | "ctx_keep") {
            return Err("transcript catch-up is incomplete; retry after the next notice".into());
        }
        match name {
            // The tools that act on the transcript need a session Magic Context
            // compacts; the catalog never offers them to any other.
            "ctx_reduce" | "ctx_expand" | "ctx_keep" if self.tools_only => Err(format!(
                "{name} works only in a session Magic Context compacts."
            )),
            "ctx_reduce" => {
                self.ctx_reduce_observed(
                    client,
                    input,
                    #[cfg(test)]
                    observation.facts.as_deref_mut(),
                )
                .await
            }
            "ctx_keep" if self.features.ctx_keep => {
                let answer = self.ctx_keep(
                    settings,
                    input,
                    #[cfg(test)]
                    observation.facts.as_deref_mut(),
                );
                #[cfg(test)]
                if let Some(facts) = observation.facts.as_deref_mut().filter(|_| answer.is_err()) {
                    context::keep_error(facts);
                }
                answer
            }
            "ctx_memory" => {
                let db = self
                    .db
                    .as_ref()
                    .ok_or("ctx_memory needs the context store")?;
                let project = self.project.as_ref();
                if project.is_some() && self.memory_project().is_none() {
                    return Err(
                        "Error: This project's id uses the reserved agent memory namespace.".into(),
                    );
                }
                if project.is_none() && self.workspace_head().is_none() {
                    return Err("Error: Could not resolve project identity for memory action: the session has no project.".into());
                }
                let keeper_action = matches!(input["action"].as_str(), Some("accept" | "keep"));
                let keeper = project.filter(|_| keeper_action).and_then(|project| {
                    options
                        .dreamer
                        .filter(|settings| settings.keeper_runs_for(&project.id))
                        .map(|settings| (project, settings))
                });
                if keeper.is_some() {
                    let context = self.memory_context.as_ref();
                    if let Some(reason) = crate::memory_categories::pack_state(context).reason {
                        return Err(format!("Cannot use the keeper: {reason}."));
                    }
                    let profile = crate::memory_profile::prompt_profile(context)
                        .map_err(|error| error.detail)?;
                    if gate::declaration(&profile).is_none() {
                        return Err(
                            "The project's memory pack does not enable a keeper task.".into()
                        );
                    }
                }
                let lines = if let Some((project, keeper)) =
                    keeper.filter(|_| input["action"] == "accept")
                {
                    let root = std::path::PathBuf::from(&project.root);
                    let branches = keeper
                        .branches
                        .get(&project.id)
                        .cloned()
                        .unwrap_or_default();
                    on_blocking_thread(move || Lines::discover(&root, &branches).ok()).await
                } else {
                    None
                };
                let policy = keeper.map(|_| {
                    let now = chrono::Local::now();
                    proposals::Policy {
                        today: now.date_naive(),
                        now: now.timestamp_millis(),
                        lines: lines.as_ref(),
                    }
                });
                // A memory the agent saves or rewrites records the git line
                // its session's folder is on now.
                let writes = matches!(
                    input.get("action").and_then(Value::as_str),
                    Some("write" | "update" | "merge")
                );
                let line = if let Some(project) = project.filter(|_| writes) {
                    let line =
                        crate::memory_line::of_folder_async(Some(project.root.clone())).await;
                    timing.mark("memory_line");
                    line
                } else {
                    None
                };
                let who = crate::memory_writes::Writer {
                    harness: &self.key.harness,
                    session: &self.key.session,
                    project: project.map_or("", |project| project.id.as_str()),
                    authority: self.authority.as_ref(),
                    line: line.as_ref(),
                };
                // The newest message the session has seen: a fact the agent
                // passes to the user-profile review names it as its source.
                let ordinal = self.index.entries().last().map(|entry| entry.ordinal);
                // The shared connection may be held by another call; the
                // stamp inside separates waiting for it from the call itself.
                let answer = db.with_connection(|conn| {
                    timing.mark("write_wait");
                    let reader = crate::memory_profile::visibility::Reader::for_session(
                        self.memory_context.as_ref(),
                    );
                    crate::memory_tool::call_with_keeper(
                        conn,
                        &who,
                        input,
                        ordinal,
                        &reader,
                        policy.as_ref(),
                    )
                });
                timing.mark("memory");
                // A call may change the project's memories, the workspace's,
                // or the person's pending observations; each owner's app
                // pages reload.
                answer.map(|reply| {
                    for change in reply.changed {
                        db.changed(change);
                    }
                    reply.text
                })
            }
            "ctx_search" => {
                let db = Arc::clone(
                    self.db
                        .as_ref()
                        .ok_or("ctx_search needs the context store")?,
                );
                let empty = std::collections::BTreeMap::new();
                let scope = Arc::new(crate::search::OwnedScope::of(
                    &self.search_scope(settings, &empty),
                ));
                timing.mark("scope");
                let (by_ids, stamps) = {
                    let (db, scope, input) = (Arc::clone(&db), Arc::clone(&scope), input.clone());
                    on_blocking_thread(move || {
                        db.with_search_reader(|conn, _| {
                            let mut stamps = crate::tool_timing::Stamps::default();
                            stamps.mark("ids_wait");
                            let answer = crate::search::by_ids(conn, &scope.scope(None), &input);
                            stamps.mark("ids");
                            (answer, stamps)
                        })
                    })
                    .await
                };
                timing.append(&stamps);
                if let Some(answer) = by_ids {
                    return answer;
                }
                // Embedded once, before the store is touched, so the request
                // to the endpoint never holds the connection.
                let query = input.get("query").and_then(Value::as_str).unwrap_or("");
                let mut budget_blocked = false;
                let (embedded, meaning_note) = match &settings.embedding {
                    Some(provider)
                        if crate::search::needs_embedding(
                            input,
                            settings.memory_enabled,
                            settings.git_commits_enabled,
                        ) =>
                    {
                        let (vector, outcome) = provider.search_query_outcome(query.trim()).await;
                        timing.mark_detail("embed", outcome);
                        match vector {
                            Ok(vector) => (
                                Some((vector, provider.model_id(), provider.chunk_model_id())),
                                None,
                            ),
                            Err(crate::embedding::SearchFailure::Budget) => {
                                budget_blocked = true;
                                (None, None)
                            }
                            Err(reason) => (None, Some(meaning_skipped(reason))),
                        }
                    }
                    None if settings.invalid_remote_embedding => (
                        None,
                        Some("Matched by words only: the remote meaning search service is not set up correctly."),
                    ),
                    _ => (None, None),
                };
                let meaning_note =
                    meaning_note.filter(|_| crate::search::wants_meaning(input, &scope));
                self.search_reranked(
                    client,
                    settings,
                    db,
                    scope,
                    embedded,
                    meaning_note,
                    budget_blocked,
                    input,
                    fork,
                    timing,
                )
                .await
            }
            "ctx_note" => {
                let db = self.db.as_ref().ok_or("ctx_note needs the context store")?;
                let scope = crate::context_db::NoteScope {
                    harness: self.key.harness.clone(),
                    session: self.key.session.clone(),
                    project: self.project.as_ref().map(|project| project.id.clone()),
                };
                let anchor = self.index.entries().last().map(|entry| entry.ordinal);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_millis() as i64);
                let answer = crate::notes::run(db, &scope, input, anchor, now);
                if let (Ok(_), Some(project)) = (&answer, scope.project) {
                    if crate::notes::writes(input) {
                        db.changed(crate::app_read::Change::Notes {
                            project,
                            session: Some(self.key.clone()),
                        });
                    }
                }
                answer
            }
            "ctx_expand" => {
                let last_summarized = self
                    .summaries
                    .last()
                    .and_then(|summary| u64::try_from(summary.end_message).ok());
                let summarized = self.summaries_cover_numbers();
                // A fork's call records refused tag numbers too. The runner's
                // `numbers_unknown` refusal is permanent for the session, so the
                // set only caches its answer: `ctx_expand` and `ctx_reduce` give
                // the same refusal for those tags with or without the record,
                // and keeping it honours the compaction contract's rule that
                // ck-mc never asks the runner for those tags again.
                let reader = self.read_wait.reader(client);
                crate::expand::run_observed(
                    &reader,
                    &self.key,
                    self.limits,
                    crate::expand::Request {
                        input,
                        last_summarized,
                        counter: self.counter(),
                    },
                    crate::expand::NumbersUnknown {
                        refused: &mut self.numbers_unknown_tags,
                        summarized,
                    },
                    #[cfg(test)]
                    observation.facts.as_deref_mut(),
                )
                .await
                .map_err(|error| tool_read_failure(error, reader.retry_remaining()))
            }
            other => Err(format!("unknown tool {other}")),
        }
    }

    /// An explicit `ctx_search`, reranked when its query reads as prose and a
    /// reranker is configured (see [`crate::search::rerank`]). The store is
    /// not held while the reranker scores, and any failure keeps the ordinary
    /// ranking. Each step's end is stamped in `timing`. A call on a fork
    /// (`fork`) answers the same but counts no memory retrieval.
    #[allow(clippy::too_many_arguments)]
    async fn search_reranked<C: RunnerClient>(
        &self,
        client: &C,
        settings: &Settings,
        db: Arc<ContextDb>,
        scope: Arc<crate::search::OwnedScope>,
        embedded: Option<(Vec<f32>, String, String)>,
        meaning_note: Option<&str>,
        mut budget_blocked: bool,
        input: &Value,
        fork: bool,
        timing: &mut crate::tool_timing::ToolTiming,
    ) -> Result<String, String> {
        use crate::search::rerank::{self, Reranker, Skipped};
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let prose =
            !budget_blocked && settings.rerank != Reranker::Off && rerank::is_prose_query(query);
        // Synapse's model is pinned before any lane is read, so a missing
        // Synapse costs no extra retrieval. Only the module the settings name
        // is asked, here and for the scores.
        let mut pinned = None;
        let mut skipped_note = None;
        if let (true, Reranker::Synapse(module)) = (prose, &settings.rerank) {
            match rerank::pin_synapse(
                module,
                tokio::time::Instant::now() + rerank::SYNAPSE_DEADLINE,
                |method| client.synapse_call(&self.key, module, method, serde_json::json!({})),
            )
            .await
            {
                Ok(pin) => pinned = Some(pin),
                Err(failure) => {
                    failure.log(module);
                    skipped_note = Some(failure.line());
                }
            }
            timing.mark_detail(
                "pin",
                if pinned.is_some() {
                    "pinned"
                } else {
                    "skipped"
                },
            );
        }
        let pool = match (&settings.rerank, &pinned) {
            (Reranker::Synapse(_), Some(_)) => Some(rerank::POOL),
            (Reranker::Remote(remote), _) if prose => Some(remote.top_n),
            _ => None,
        };
        let prepare = |embedded: Option<(Vec<f32>, String, String)>, pool| {
            let (db, scope, input) = (Arc::clone(&db), Arc::clone(&scope), input.clone());
            on_blocking_thread(move || {
                db.with_search_reader(|conn, coverage| {
                    let mut stamps = crate::tool_timing::Stamps::default();
                    stamps.mark("read_wait");
                    let scope = scope.scope(embedded.as_ref().map(semantic));
                    let prepared = crate::search::prepare_stamped(
                        conn,
                        coverage,
                        &scope,
                        &input,
                        pool,
                        &mut stamps,
                    );
                    (prepared, stamps)
                })
            })
        };
        let (prepared, stamps) = prepare(embedded, pool).await;
        timing.append(&stamps);
        timing.mark("read_end");
        let mut prepared = prepared?;
        if !prepared.candidates().is_empty() {
            let texts = prepared.candidates().to_vec();
            let scored = match (&settings.rerank, &pinned) {
                (Reranker::Synapse(module), Some(pin)) => {
                    rerank::synapse_scores(
                        module,
                        pin,
                        prepared.query(),
                        &texts,
                        rerank::ScoreWindow {
                            deadline: tokio::time::Instant::now() + rerank::SYNAPSE_DEADLINE,
                            first_budget: rerank::SYNAPSE_DEADLINE,
                            max_queue: rerank::SYNAPSE_QUEUE,
                            timeout_reason: "deadline_exceeded",
                        },
                        |request, _| {
                            client.synapse_call(&self.key, module, "rerank.score", request)
                        },
                    )
                    .await
                }
                (Reranker::Remote(remote), _) => {
                    rerank::remote_scores(remote, prepared.query(), &texts).await
                }
                _ => Err(Skipped("validation".into())),
            };
            timing.mark_detail(
                "rerank",
                match (&settings.rerank, scored.is_ok()) {
                    (Reranker::Synapse(_), true) => "synapse,scored",
                    (Reranker::Synapse(_), false) => "synapse,fallback",
                    (Reranker::Remote(_), true) => "remote,scored",
                    (Reranker::Remote(_), false) => "remote,fallback",
                    (Reranker::Off, _) => "fallback",
                },
            );
            match (scored, &settings.rerank) {
                (Ok(scores), _) => prepared.reorder(&scores),
                (Err(skip), Reranker::Synapse(_)) => skipped_note = Some(skip.local_line()),
                (Err(Skipped(reason)), Reranker::Remote(_)) if reason == crate::spend::SKIPPED => {
                    // The initial pool may contain semantic hits. A budget
                    // refusal returns the same results as a keyword-only read.
                    budget_blocked = true;
                    let (words, stamps) = prepare(None, None).await;
                    timing.append(&stamps);
                    prepared = words?;
                }
                (Err(Skipped(reason)), reranker) => {
                    rerank::log_fallback(&reason);
                    if matches!(reranker, Reranker::Remote(_)) {
                        skipped_note = Some(rerank::skipped_line(&reason));
                    }
                }
            }
        }
        timing.results(prepared.results());
        let notices = if budget_blocked {
            [Some(crate::spend::NOTICE), None]
        } else {
            [meaning_note, skipped_note.as_deref()]
        };
        let mut footer = String::new();
        for line in notices.into_iter().flatten() {
            footer.push('\n');
            footer.push_str(line);
        }
        // Counting retrievals is the reply's one write, and it feeds memory
        // ranking and the dreamer's memory curation; a fork's reply skips it,
        // and so never waits for the shared connection either.
        let (answer, stamps) = if fork {
            let answer = crate::search::render_reply(None, &scope.scope(None), prepared, &footer);
            let mut stamps = crate::tool_timing::Stamps::default();
            stamps.mark("finish");
            (answer, stamps)
        } else {
            on_blocking_thread(move || {
                // The shared connection may be held by another call; the stamp
                // inside separates waiting for it from the reply's own work.
                db.with_connection(|conn| {
                    let mut stamps = crate::tool_timing::Stamps::default();
                    stamps.mark("write_wait");
                    let answer = crate::search::render_reply(
                        Some(conn),
                        &scope.scope(None),
                        prepared,
                        &footer,
                    );
                    stamps.mark("finish");
                    (answer, stamps)
                })
            })
            .await
        };
        timing.append(&stamps);
        Ok(answer)
    }

    /// What a search may read for this session: messages up to the last
    /// summary (later ones are in the model's view), and the memories of its
    /// project and of its current workspace other than those the history head
    /// shows in full. The head is the two messages a
    /// view inserts at the start of the request: the baseline of summaries,
    /// docs and memories, and what changed since that baseline.
    pub(super) fn search_scope<'a>(
        &'a self,
        settings: &Settings,
        empty: &'a std::collections::BTreeMap<i64, String>,
    ) -> crate::search::Scope<'a> {
        let root = self
            .project
            .as_ref()
            .map(|project| std::path::Path::new(&project.root));
        crate::search::Scope {
            harness: &self.key.harness,
            session: &self.key.session,
            project: self.project.as_ref().map(|project| project.id.as_str()),
            // The workspace the head reads too: Entorhinal's, from the memory
            // context, which follows the project when it moves.
            workspace: self.memory_workspace(),
            agent: self.workspace_head().map(|head| head.agent.as_str()),
            memory_reader: crate::memory_profile::visibility::Reader::for_session(
                self.memory_context.as_ref(),
            ),
            cutoff: self
                .summaries
                .last()
                .map_or(i64::MAX, |summary| summary.end_message),
            visible_messages: (self.summaries.is_empty() && !self.tools_only).then(|| {
                let edited = self.edited(self.cut);
                self.index
                    .entries()
                    .iter()
                    .filter(|entry| {
                        crate::neutral::carried_parts(entry)
                            .any(|part| !edited.covers(&entry.mid, &part.id))
                    })
                    .map(|entry| entry.ordinal as i64)
                    .collect()
            }),
            seen: self
                .baseline
                .as_ref()
                .map_or(empty, |baseline| &baseline.seen),
            memory_enabled: settings.memory_enabled,
            git_commits_enabled: settings.git_commits_enabled,
            git_repository: root.map(|root| root.join(".git").exists()),
            semantic: None,
        }
    }

    /// The `pre_user` hook: what goes after a person's message as the runner
    /// stores it. A message that is only reminders or notices is not a
    /// person's, and gets nothing. A commit's age in the hint counts to
    /// `now_ms`.
    pub async fn pre_user(
        &self,
        settings: &Settings,
        text: &str,
        now_ms: u64,
    ) -> crate::pre_user::Addition {
        let mut answer = crate::pre_user::Addition::default();
        if !crate::search::text::is_meaningful_user_text(text) {
            return answer;
        }
        let auto = &settings.auto_search;
        let prompt = crate::pre_user::prompt_text(text);
        if !self.features.auto_memory
            || !auto.enabled
            || crate::pre_user::has_hint(text)
            || crate::search::text::utf16_len(&prompt) < auto.min_prompt_chars
        {
            return answer;
        }
        let Some(db) = &self.db else {
            return answer;
        };
        // The separate SQLite reader is real in tests, but both deadline
        // checks need to follow the fixture clock rather than its scheduling.
        #[cfg(test)]
        let started = tokio::time::Instant::now();
        #[cfg(not(test))]
        let started = std::time::Instant::now();
        let deadline = std::time::Duration::from_millis(crate::pre_user::AUTO_SEARCH_TIMEOUT_MS);
        let embed_budget = std::time::Duration::from_millis(200);
        let search = async {
            let embedded = match &settings.embedding {
                Some(provider) => tokio::time::timeout(
                    embed_budget,
                    provider.embed_query_with_budget(&prompt, embed_budget),
                )
                .await
                .ok()
                .flatten()
                .map(|vector| (vector, provider.model_id(), provider.chunk_model_id())),
                None => None,
            };
            let empty = std::collections::BTreeMap::new();
            let scope = crate::search::OwnedScope::of(&self.search_scope(settings, &empty));
            let (db, prompt) = (db.clone(), prompt.clone());
            // SQLite and its connections are synchronous. Keep both off
            // the session worker so the deadline can expire during the read.
            tokio::task::spawn_blocking(move || {
                db.with_search_reader(|conn, coverage| {
                    let scope = scope.scope(embedded.as_ref().map(semantic));
                    crate::search::auto_hits(conn, coverage, &scope, &prompt)
                })
            })
            .await
            .unwrap_or_default()
        };
        let Ok(hits) = tokio::time::timeout(deadline, search).await else {
            tracing::info!(
                session = %self.key.session,
                "ck-mc: session: memory search took too long; the message has no hint"
            );
            return answer;
        };
        if started.elapsed() >= deadline {
            return answer;
        }
        answer.append =
            crate::search::build_hint(hits, auto.score_threshold, &prompt, now_ms as i64)
                .map(|hint| format!("\n\n{hint}"));
        answer
    }

    /// `ctx_keep`: the model names what it still needs, in order of
    /// importance. Tags are kept in that order up to `keep_max_percentage`
    /// of the usable window; the rest are named in the answer rather than
    /// refused, since a refusal would only cost another turn.
    fn ctx_keep(
        &mut self,
        settings: &Settings,
        input: &Value,
        #[cfg(test)] facts: Option<&mut Collector>,
    ) -> Result<String, String> {
        let spec = input.get("tags").and_then(Value::as_str).ok_or(
            "ctx_keep needs `tags`, the tags to keep, most important first, such as \"12,3-5\"",
        )?;
        if input
            .get("note")
            .and_then(Value::as_str)
            .is_none_or(|note| note.trim().is_empty())
        {
            return Err(
                "ctx_keep needs `note`: a few lines on where you are and what comes next".into(),
            );
        }
        let tags = reduce::parse_tags_in_order(spec)?;
        let cap = (pass::usable_window(&self.conditions) as f64 * settings.keep_max_percentage
            / 100.0) as u64;
        let mut kept = BTreeSet::new();
        let (mut kept_tags, mut over, mut missing) = (Vec::new(), Vec::new(), Vec::new());
        let mut used = 0;
        for tag in tags {
            let Some((entry, part)) = self.index.find_tag(tag) else {
                missing.push(tag);
                continue;
            };
            let cost = tokens::part(part);
            if used + cost > cap {
                over.push(tag);
                continue;
            }
            used += cost;
            kept.insert((entry.mid.clone(), part.id.clone()));
            kept_tags.push(tag);
        }
        let mut answer = if kept_tags.is_empty() {
            "Keeping only your task and the newest items.".to_owned()
        } else {
            format!(
                "Keeping {} (about {used} tokens), with your task and the newest items.",
                list(&kept_tags)
            )
        };
        answer.push_str(" Messages from the person also stay. Everything else before this call is removed before your next step.");
        if !over.is_empty() {
            answer.push_str(&format!(
                " Not kept, over the limit of {cap} tokens: {}.",
                list(&over)
            ));
        }
        if !missing.is_empty() {
            answer.push_str(&format!(" Not found: {}.", list(&missing)));
        }
        self.pending_keep = Some(kept);
        // The runner may index the call before invoking the tool. Its stored
        // arguments can differ from the invocation; only a call already used
        // by an earlier keep needs to wait for a new boundary.
        self.pending_keep_after = lanes::keep_call(&self.index)
            .filter(|entry| self.handled_keep_call == Some(entry.ordinal))
            .map(|entry| KeepWait {
                call_ordinal: entry.ordinal,
                indexed_through: self
                    .index
                    .entries()
                    .last()
                    .map_or(entry.ordinal, |last| last.ordinal),
            });
        #[cfg(test)]
        if let Some(facts) = facts {
            context::kept(facts, &kept_tags, &missing, &over);
        }
        Ok(answer)
    }

    #[cfg(test)]
    pub(super) async fn ctx_reduce<C: RunnerClient>(
        &mut self,
        client: &C,
        input: &Value,
    ) -> Result<String, String> {
        self.ctx_reduce_observed(client, input, None).await
    }

    async fn ctx_reduce_observed<C: RunnerClient>(
        &mut self,
        client: &C,
        input: &Value,
        #[cfg(test)] facts: Option<&mut Collector>,
    ) -> Result<String, String> {
        let Some(spec) = input
            .get("drop")
            .and_then(Value::as_str)
            .filter(|spec| !spec.is_empty())
        else {
            #[cfg(test)]
            context::reduce_error(facts);
            return Ok("Error: 'drop' must be provided as a string of tag numbers, for example {\"drop\": \"3-5,8\"}.".into());
        };
        let tags = match reduce::parse_tags(spec) {
            Ok(tags) => tags,
            Err(error) => {
                #[cfg(test)]
                context::reduce_error(facts);
                return Ok(format!("Error: Invalid range syntax. {error}"));
            }
        };
        // The bounded live index no longer holds compacted tags. Ask the raw
        // transcript for missing handles before classifying them as unknown.
        let missing: Vec<_> = tags
            .iter()
            .copied()
            .filter(|tag| self.index.find_tag(*tag).is_none())
            .collect();
        // Numbers the runner already refused as unknown are never asked
        // for again (compaction contract W1.3, `numbers_unknown`).
        let refused: Vec<_> = missing
            .iter()
            .copied()
            .filter(|tag| self.numbers_unknown_tags.contains(tag))
            .collect();
        if !refused.is_empty() {
            #[cfg(test)]
            context::reduce_error(facts);
            // A `session` chat's plan may not carry `ctx_expand`, so its
            // error names no tool the model may not have.
            return Ok(crate::reads::numbers_unknown_error_for(
                &refused,
                self.summaries_cover_numbers(),
                !self.preset.clean_slate(),
            ));
        }
        let archived = if missing.is_empty() {
            Vec::new()
        } else {
            let reader = self.read_wait.reader(client);
            match crate::reads::by_tags_placed(&reader, &self.key, missing, self.limits).await {
                Ok(entries) => entries,
                Err(crate::reads::TagsRead::NumbersUnknown(refused)) => {
                    #[cfg(test)]
                    context::reduce_error(facts);
                    self.numbers_unknown_tags.extend(refused.iter().copied());
                    // A `session` chat's plan may not carry `ctx_expand`, so
                    // its error names no tool the model may not have.
                    return Ok(crate::reads::numbers_unknown_error_for(
                        &refused,
                        self.summaries_cover_numbers(),
                        !self.preset.clean_slate(),
                    ));
                }
                Err(crate::reads::TagsRead::Failed(error)) => {
                    #[cfg(test)]
                    context::reduce_error(facts);
                    return Err(tool_read_failure(error, reader.retry_remaining()));
                }
            }
        };
        let find = |tag: u64| {
            self.index.find_tag(tag).or_else(|| {
                archived.iter().find_map(|entry| {
                    crate::neutral::carried_parts(entry)
                        .find(|part| part.tag == Some(tag))
                        .map(|part| (entry, part))
                })
            })
        };
        let unknown: Vec<_> = tags
            .iter()
            .copied()
            .filter(|tag| find(*tag).is_none())
            .collect();
        if !unknown.is_empty() {
            #[cfg(test)]
            context::reduce_error(facts);
            return Ok(format!(
                "Error: Unknown tag(s) {}. Check available tags in conversation.",
                list(&unknown)
            ));
        }
        let first = self
            .features
            .keep_first_message
            .then(|| {
                crate::neutral::first_request_entry(self.index.entries())
                    .map(|entry| entry.mid.as_str())
            })
            .flatten();
        let edited = self.edited(self.cut);
        let mut stamped = 0;
        let mut self_stamps = 0;
        let mut skipped = Vec::new();
        let mut summarized = Vec::new();
        let mut selected = Vec::new();
        #[cfg(test)]
        let mut stamped_tags = Vec::new();
        let requested = tags.len();
        for tag in tags {
            let (entry, part) = find(tag).expect("all tags resolved");
            match reduce::classify_stamp(
                entry,
                part,
                self.cut,
                first,
                edited.covers(&entry.mid, &part.id),
                &self.queued,
            ) {
                reduce::Stamp::Queue(key) => {
                    selected.push(key);
                    stamped += 1;
                    #[cfg(test)]
                    if facts.is_some() {
                        stamped_tags.push(tag);
                    }
                }
                reduce::Stamp::AcknowledgeOnly => {
                    stamped += 1;
                    #[cfg(test)]
                    if facts.is_some() {
                        stamped_tags.push(tag);
                    }
                }
                reduce::Stamp::Skip(reason) => skipped.push((tag, reason)),
                reduce::Stamp::SelfCall => self_stamps += 1,
                reduce::Stamp::BeforeCut => summarized.push(tag),
            }
        }
        if !summarized.is_empty() && summarized.len() == requested {
            #[cfg(test)]
            context::reduce_error(facts);
            let conflicts = summarized
                .iter()
                .map(|tag| format!("§{tag}§ is from before compaction"))
                .collect::<Vec<_>>();
            return Ok(format!(
                "Error: Conflicting operations — {}.",
                conflicts.join("; ")
            ));
        }
        let mut added = false;
        for key in selected {
            if self.queued.insert(key.clone()) {
                self.app_projection.dirty.insert(key.0.clone());
                self.app.stamps.insert(key, crate::app_read::now_ms());
                added = true;
            }
        }
        if added {
            self.nudges.reduced();
        }
        let mut answer = reduce::reply(stamped, self_stamps);
        #[cfg(test)]
        let mut skip_spans = Vec::new();
        if !skipped.is_empty() {
            if !answer.is_empty() {
                answer.push(' ');
            }
            answer.push_str("Skipped: ");
            for (index, (tag, reason)) in skipped.into_iter().enumerate() {
                if index > 0 {
                    answer.push_str("; ");
                }
                #[cfg(test)]
                let start = answer.len();
                write!(answer, "§{tag}§ {}", reason.reply()).expect("write to String");
                #[cfg(test)]
                if facts.is_some() {
                    skip_spans.push(context::SkippedStamp::new(tag, reason, start..answer.len()));
                }
            }
            answer.push('.');
        }
        if answer.is_empty() {
            answer =
                "All requested tags were already queued or processed. No new action is needed."
                    .into();
        }
        if !summarized.is_empty() {
            answer.push_str("\nSkipped (already summarized): ");
            for (index, tag) in summarized.into_iter().enumerate() {
                if index > 0 {
                    answer.push_str(", ");
                }
                #[cfg(test)]
                let start = answer.len();
                write!(answer, "§{tag}§").expect("write to String");
                #[cfg(test)]
                if facts.is_some() {
                    skip_spans.push(context::SkippedStamp::before_cut(tag, start..answer.len()));
                }
            }
            answer.push('.');
        }
        #[cfg(test)]
        if let Some(facts) = facts {
            facts.context = Some(context::ContextFacts::Reduce(
                context::ReduceObservation::accepted(&stamped_tags, self_stamps, added, skip_spans),
            ));
        }
        Ok(answer)
    }

    pub(super) fn summary_on_its_way(&self, settings: &Settings) -> bool {
        // A floor mark holds work only if the next current notice can use it.
        // Leave the mark armed during a wait or a spent drain window, but let
        // the work land now rather than hold it for a run that cannot start.
        self.features.summarizer && (self.summarizing || self.floor_lift_ready(settings))
    }
}

fn meaning_skipped(reason: crate::embedding::SearchFailure) -> &'static str {
    use crate::embedding::SearchFailure;
    match reason {
        SearchFailure::Unavailable => {
            "Matched by words only: meaning search is not available on this computer."
        }
        SearchFailure::TimedOut => {
            "Matched by words only: the meaning search provider did not answer in time."
        }
        SearchFailure::Failed => {
            "Matched by words only: the meaning search provider refused or failed."
        }
        SearchFailure::Budget => crate::spend::NOTICE,
    }
}

fn tool_read_failure(mut error: String, remaining: Option<std::time::Duration>) -> String {
    if let Some(wait) = remaining {
        // Round up so the suggested call does not land before the deadline.
        let (unit, label) = if wait.as_secs() < 120 {
            (1, "second")
        } else {
            (60, "minute")
        };
        let amount = wait.as_nanos().div_ceil(unit * 1_000_000_000);
        let plural = if amount == 1 { "" } else { "s" };
        error.push_str(&format!(
            "\nThe runner cannot serve this read now; try again in about {amount} {label}{plural}."
        ));
    }
    error
}

#[cfg(test)]
mod context_facts_tests {
    use super::*;
    use crate::{
        client::{Child, ClientError},
        tool_views::ToolView,
    };
    use cortexkit_role_compaction::{
        part::{FileMedia, Part, ToolPart, ToolStatus},
        read::{Entry, Head, NoticeOrigin, ReadPage, Role},
        rules::{EditCost, ProviderRules, SignedParts},
        setup::ModelRef,
        view::{AppliedViewAnswer, ApplyViewAnswer},
    };
    use cortexkit_role_llm_runner::{
        run::{RunResult, RunResultRequest},
        send::SendReply,
    };
    use serde_json::json;

    #[derive(Default)]
    struct Runner {
        refuse: bool,
    }

    impl RunnerClient for Runner {
        async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
            if self.refuse {
                Err(ClientError::refused(
                    cortexkit_role_compaction::wire::codes::NUMBERS_UNKNOWN,
                    "unplaced",
                ))
            } else {
                Ok(ReadPage::new(vec![], Head::new()))
            }
        }
        async fn apply_view(
            &self,
            _: &SessionRef,
            _: ApplyViewRequest,
        ) -> Result<ApplyViewAnswer, ClientError> {
            unreachable!("tools do not publish a view")
        }
        async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
            unreachable!()
        }
        async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
            unreachable!()
        }
        async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
            unreachable!()
        }
        async fn child_result(
            &self,
            _: &Child,
            _: RunResultRequest,
        ) -> Result<RunResult, ClientError> {
            unreachable!()
        }
    }

    fn session(entries: impl IntoIterator<Item = Entry>) -> Session {
        let route = Route {
            session: SessionRef::new("test", "mock", "stamp-facts"),
            project: None,
            workdir: None,
            agent_id: None,
        };
        let request = SetupRequest::new(
            "worker",
            ModelRef::new("test", "model"),
            100_000,
            1_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        let mut session = Session::new(
            &route,
            &request,
            Features {
                ctx_keep: true,
                ..Features::NONE
            },
            None,
        );
        session.index_ready = true;
        session.index.extend(entries);
        session
    }

    fn entry(ordinal: u64, tag: u64, role: Role, body: PartBody) -> Entry {
        Entry::new(
            ordinal,
            format!("m{ordinal}"),
            role,
            0,
            vec![Part::new("p", body).with_tag(tag)],
        )
    }

    fn text(ordinal: u64, words: &str) -> Entry {
        entry(
            ordinal,
            ordinal,
            Role::Assistant,
            PartBody::Text { text: words.into() },
        )
    }

    async fn call(
        session: &mut Session,
        runner: &Runner,
        view: ToolView,
        input: Value,
    ) -> (String, Value, Option<Value>) {
        let mut collector = Collector::default();
        let reply = session
            .tool_timed_observed(
                runner,
                &Settings::default(),
                match view {
                    ToolView::Reduce => "ctx_reduce",
                    ToolView::Keep => "ctx_keep",
                    _ => unreachable!(),
                },
                &input,
                ToolOptions {
                    fork: false,
                    dreamer: None,
                },
                ToolObservation {
                    timing: &mut crate::tool_timing::ToolTiming::new(std::time::Instant::now()),
                    facts: Some(&mut collector),
                },
            )
            .await
            .expect("legacy reply is Ok, even for these tool errors");
        fn wire<A: serde::Serialize, F: serde::Serialize, D: serde::Serialize>(
            facts: crate::tool_facts::Facts<A, F, D>,
        ) -> (Value, Option<Value>) {
            let (record, detail) = facts.into_record(12);
            (
                serde_json::to_value(record).unwrap(),
                detail.map(|detail| serde_json::to_value(detail).unwrap()),
            )
        }
        let (body, detail) = match collector.context.unwrap() {
            context::ContextFacts::Reduce(observation) => wire(observation.facts),
            context::ContextFacts::Keep(facts) => wire(facts),
            _ => unreachable!(),
        };
        cortexkit_role_tool_display::schema::validate_record(
            body.as_object().unwrap(),
            &view.record_schema(),
        )
        .unwrap();
        if let Some(detail) = &detail {
            cortexkit_role_tool_display::schema::validate_detail(detail.as_object().unwrap())
                .unwrap();
        }
        (reply, body, detail)
    }

    fn summary(view: ToolView, body: &Value) -> String {
        view.summary()
            .cases
            .into_iter()
            .find(|case| {
                case.when
                    .as_ref()
                    .is_none_or(|when| body[&when.field] == when.is)
            })
            .unwrap()
            .verb
    }

    #[tokio::test]
    async fn acknowledgement_only_is_noop_after_a_queue_write() {
        let mut session = session([text(1, "one")]);
        for effect in ["applied", "noop"] {
            let (reply, record, detail) = call(
                &mut session,
                &Runner::default(),
                ToolView::Reduce,
                json!({"drop":"1"}),
            )
            .await;
            assert_eq!(reply, "1 tag stamped.");
            assert_eq!(
                record,
                json!({"durationMs":12,"outcome":"success","action":"drop","effect":effect,"count":1,"ranges":"1"})
            );
            assert!(detail.is_none());
            assert_eq!(session.queued.len(), 1);
            assert_eq!(
                summary(ToolView::Reduce, &record),
                if effect == "noop" {
                    "Made no change"
                } else {
                    "Stamped items"
                }
            );
        }
    }

    #[tokio::test]
    async fn queued_self_and_before_cut_are_independent() {
        let mut session = session([
            text(1, "summarized"),
            text(2, "queued"),
            entry(
                3,
                3,
                Role::Assistant,
                PartBody::Tool(ToolPart::new(
                    "call",
                    "ctx_reduce",
                    json!({}),
                    ToolStatus::Completed,
                )),
            ),
        ]);
        session.cut = Some(1);
        let (reply, record, detail) = call(
            &mut session,
            &Runner::default(),
            ToolView::Reduce,
            json!({"drop":"1-3"}),
        )
        .await;
        assert_eq!(reply, "1 tag stamped.\nSkipped (already summarized): §1§.");
        assert_eq!(
            record,
            json!({"durationMs":12,"outcome":"partial","action":"drop","effect":"applied","count":1,"ranges":"2","selfCount":1,"skipped":1,"skipReasons":"before_cut"})
        );
        assert_eq!(
            detail.unwrap()["skipped"],
            json!([{"range":"1","reason":"before_cut"}])
        );
        assert_eq!(session.queued, BTreeSet::from([("m2".into(), "p".into())]));

        let (reply, record, _) = call(
            &mut session,
            &Runner::default(),
            ToolView::Reduce,
            json!({"drop":"3"}),
        )
        .await;
        assert_eq!(
            reply,
            "Nothing stamped: ctx_reduce calls are cleaned up automatically."
        );
        assert_eq!(
            record,
            json!({"durationMs":12,"outcome":"success","selfCount":1})
        );
        assert_eq!(summary(ToolView::Reduce, &record), "Requested stamping");
    }

    #[tokio::test]
    async fn protected_skips_keep_their_exact_replies_and_route_neutrally() {
        use cortexkit_role_compaction::read::HostFrame;
        use cortexkit_role_llm_runner::attribution::host_frames::{
            CLAUDE_CODE_MID_TURN, CLAUDE_CODE_MID_TURN_HEAD, CLAUDE_CODE_MID_TURN_TAIL,
        };
        let mut file = entry(
            2,
            2,
            Role::User,
            PartBody::File(FileMedia::inline("text/plain", Some(10_000))),
        );
        file.parts.push(Part::new(
            "words",
            PartBody::Text {
                text: format!(
                    "{CLAUDE_CODE_MID_TURN_HEAD}Protected words{CLAUDE_CODE_MID_TURN_TAIL}"
                )
                .into(),
            },
        ));
        let file = file
            .with_host_frame(
                HostFrame::new(
                    "words",
                    CLAUDE_CODE_MID_TURN,
                    CLAUDE_CODE_MID_TURN_HEAD.len() as u32,
                    CLAUDE_CODE_MID_TURN_TAIL.len() as u32,
                ),
                true,
            )
            .unwrap();
        let mut session = session([
            text(1, "kept").with_notice(NoticeOrigin::new("core").with_keep(true)),
            file,
            text(3, " \n"),
        ]);
        let (reply, record, _) = call(
            &mut session,
            &Runner::default(),
            ToolView::Reduce,
            json!({"drop":"1-3"}),
        )
        .await;
        assert_eq!(reply, "Skipped: §1§ is a kept notice from the person; §2§ is a file in a protected message; §3§ is provider framing, nothing to reclaim.");
        assert_eq!(
            record,
            json!({"durationMs":12,"outcome":"success","skipped":3,"skipReasons":["protected_notice","protected_file","provider_framing"]})
        );
        assert_eq!(summary(ToolView::Reduce, &record), "Requested stamping");
        assert!(session.queued.is_empty());
    }

    #[tokio::test]
    async fn ok_errors_preserve_reply_bytes_without_any_success_facts() {
        let mut session = session([text(1, "before cut")]);
        session.cut = Some(1);
        const MISSING: &str = "Error: 'drop' must be provided as a string of tag numbers, for example {\"drop\": \"3-5,8\"}.";
        const REFUSED: &str = "Error: §99§ can't be addressed by tag number: that part of the history no longer has tag numbers the runner can establish. Read it by message instead: ctx_expand message=<ordinal>, or a start/end range.";
        for (input, refuse, expected) in [
            (json!({}), false, MISSING),
            (json!({"drop":""}), false, MISSING),
            (
                json!({"drop":"3-1"}),
                false,
                "Error: Invalid range syntax. Invalid range \"3-1\": start (3) must be <= end (1)",
            ),
            (
                json!({"drop":"2"}),
                false,
                "Error: Unknown tag(s) §2§. Check available tags in conversation.",
            ),
            (
                json!({"drop":"1"}),
                false,
                "Error: Conflicting operations — §1§ is from before compaction.",
            ),
            (json!({"drop":"99"}), true, REFUSED),
            (json!({"drop":"99"}), false, REFUSED),
        ] {
            let (reply, record, detail) =
                call(&mut session, &Runner { refuse }, ToolView::Reduce, input).await;
            assert_eq!(reply.as_bytes(), expected.as_bytes());
            assert_eq!(
                record,
                json!({"durationMs":12,"outcome":"error","effect":"none"})
            );
            assert_eq!(summary(ToolView::Reduce, &record), "Requested stamping");
            assert!(detail.is_none());
            assert!(session.queued.is_empty());
        }
    }

    #[tokio::test]
    async fn zero_selection_keep_is_applied_and_count_is_absent() {
        let mut session = session([]);
        let (reply, record, detail) = call(
            &mut session,
            &Runner::default(),
            ToolView::Keep,
            json!({"tags":"2,3","note":"continue the task"}),
        )
        .await;
        assert_eq!(reply, "Keeping only your task and the newest items. Messages from the person also stay. Everything else before this call is removed before your next step. Not found: §2§, §3§.");
        assert_eq!(
            record,
            json!({"durationMs":12,"outcome":"success","action":"keep","effect":"applied","notFound":2})
        );
        assert_eq!(detail, Some(json!({"notFound":["2-3"]})));
        assert_eq!(session.pending_keep, Some(BTreeSet::new()));
    }

    #[tokio::test]
    async fn middle_cut_keeps_only_complete_skips_and_preserves_stamp_count() {
        let tags = 1_000_000_000..=1_000_000_998;
        let mut session = session(std::iter::once(text(1, "queue me")).chain(
            tags.clone().enumerate().map(|(i, tag)| {
                entry(
                    i as u64 + 2,
                    tag,
                    Role::Assistant,
                    PartBody::Text { text: " ".into() },
                )
            }),
        ));
        let (reply, record, detail) = call(
            &mut session,
            &Runner::default(),
            ToolView::Reduce,
            json!({"drop":"1,1000000000-1000000998"}),
        )
        .await;
        let visible: Vec<_> = tags
            .filter(|tag| {
                reply.contains(&format!("§{tag}§ is provider framing, nothing to reclaim"))
            })
            .map(|tag| json!({"range":tag.to_string(),"reason":"provider_framing"}))
            .collect();
        assert!(reply.starts_with("1 tag stamped. Skipped: §1000000000§"));
        assert!(reply.ends_with("§1000000998§ is provider framing, nothing to reclaim."));
        assert!(reply.contains("bytes omitted here to fit the tool result limit"));
        assert!(visible.len() < 999);
        assert_eq!(record["outcome"], "partial");
        assert_eq!(record["count"], 1);
        assert_eq!(record["skipped"], visible.len());
        assert_eq!(detail.unwrap()["skipped"], json!(visible));
    }
}
