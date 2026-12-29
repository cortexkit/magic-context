//! The `ctx_*` tool calls and the `pre_user` hook.

use super::*;
use crate::config::ToolOptions;
use crate::dreamer::tasks::keeper::{gate, lines::Lines, page, proposals};
use crate::search::stop::Stop;

#[cfg(test)]
#[path = "message_words_tests.rs"]
mod message_words_tests;

/// What the chat's requests hold, as far as a search can rely on it.
struct AppliedSearchView<'a> {
    /// `None` when no edit changes the transcript.
    view: Option<std::borrow::Cow<'a, View>>,
    cut: Option<u64>,
    baseline: Option<&'a crate::summary::head::Baseline>,
}

pub(crate) enum MarkUndo {
    Reduce {
        stamps: Vec<(lanes::PartKey, Option<u64>)>,
        nudges: crate::nudges::State,
    },
    Keep {
        pending: Option<BTreeSet<lanes::PartKey>>,
        after: Option<KeepWait>,
    },
}

impl MarkUndo {
    pub(crate) fn apply(self, session: &mut Session) {
        match self {
            Self::Reduce { stamps, nudges } => {
                for (key, previous) in stamps {
                    session.queued.remove(&key);
                    session.app_projection.dirty.insert(key.0.clone());
                    if let Some(previous) = previous {
                        session.app.stamps.insert(key, previous);
                    } else {
                        session.app.stamps.remove(&key);
                    }
                }
                session.nudges = nudges;
            }
            Self::Keep { pending, after } => {
                session.pending_keep = pending;
                session.pending_keep_after = after;
            }
        }
    }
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
        self.tool_with_marks(client, settings, name, input, options, timing)
            .await
            .0
    }

    /// Return the changes to transcript marks so the worker can undo them
    /// if its checkpoint fails, without restoring unrelated session state.
    pub(crate) async fn tool_with_marks<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        name: &str,
        input: &Value,
        options: ToolOptions<'_>,
        timing: &mut crate::tool_timing::ToolTiming,
    ) -> (Result<String, String>, Option<MarkUndo>) {
        let mut undo = None;
        let answer = match name {
            "ctx_reduce" | "ctx_keep" if !self.tools_only && !self.index_ready => {
                Err("transcript catch-up is incomplete; retry after the next notice".into())
            }
            "ctx_reduce" if !self.tools_only => self.queue_reduce(client, input, &mut undo).await,
            "ctx_keep" if !self.tools_only && self.features.ctx_keep => {
                if self.latest_unknown {
                    self.adopt_runner_view(client).await;
                }
                if self.latest_unknown {
                    Err("The applied view could not be read. You can ask again after the next notice.".into())
                } else {
                    self.ctx_keep(settings, input, &mut undo)
                }
            }
            _ => {
                self.tool_unbounded(client, settings, name, input, options, timing)
                    .await
            }
        };
        (
            answer
                .map(crate::tool_output::bounded)
                .map_err(crate::tool_output::bounded),
            undo,
        )
    }

    async fn tool_unbounded<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        name: &str,
        input: &Value,
        options: ToolOptions<'_>,
        timing: &mut crate::tool_timing::ToolTiming,
    ) -> Result<String, String> {
        let fork = options.fork;
        match name {
            // The tools that act on the transcript need a session Magic Context
            // compacts; the catalog never offers them to any other.
            "ctx_reduce" | "ctx_expand" | "ctx_keep" if self.tools_only => Err(format!(
                "{name} works only in a session Magic Context compacts."
            )),
            "ctx_memory" => {
                let db = self
                    .db
                    .as_ref()
                    .ok_or("ctx_memory needs the context store")?;
                let project = self.project.as_ref();
                let local = self.personal()
                    && project.is_some_and(|project| {
                        db.with_connection(|conn| {
                            crate::personal::projects::held(conn, &project.id)
                        })
                        .unwrap_or(true)
                    });
                if local && input.get("level").is_some() {
                    return Err(
                        "This project keeps its memories to itself; leave `level` out.".into(),
                    );
                }
                if project.is_some() && self.memory_project().is_none() {
                    return Err(
                        "Error: This project's id uses the reserved agent memory namespace.".into(),
                    );
                }
                if project.is_none() && self.workspace_head().is_none() {
                    return Err("Error: Could not resolve project identity for memory action: the session has no project.".into());
                }
                let keeper_action = crate::memory_tool::uses_keeper(input);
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
                    // A proposal from before a change of the pack can still
                    // be declined, so that it doesn't stay open for good.
                    if gate::declaration(&profile).is_none()
                        && !crate::memory_tool::declines_proposal(input)
                    {
                        return Err(
                            "The project's memory pack does not enable a keeper task.".into()
                        );
                    }
                }
                let lines = if let Some((project, keeper)) =
                    keeper.filter(|_| crate::memory_tool::checks_keeper_files(input))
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
                let local_authority =
                    self.authority
                        .as_ref()
                        .filter(|_| local)
                        .cloned()
                        .map(|mut authority| {
                            authority.workspace_id = None;
                            authority
                        });
                let who = crate::memory_writes::Writer {
                    harness: &self.key.harness,
                    session: &self.key.session,
                    project: project.map_or("", |project| project.id.as_str()),
                    authority: local_authority.as_ref().or(self.authority.as_ref()),
                    line: line.as_ref(),
                };
                // The newest message the session has seen: a fact the agent
                // passes to the user-profile review names it as its source.
                let ordinal = self.index.entries().last().map(|entry| entry.ordinal);
                let reader = crate::memory_profile::visibility::Reader::for_session(
                    self.memory_context.as_ref(),
                );
                let answer = if crate::memory_tool::writes(input) {
                    let mut wait = crate::tool_write::Wait::default();
                    let mut first = true;
                    let answer = wait
                        .transaction(|| {
                            db.with_connection(|conn| {
                                if std::mem::take(&mut first) {
                                    timing.mark("write_wait");
                                }
                                crate::memory_tool::try_write(
                                    conn,
                                    &who,
                                    input,
                                    ordinal,
                                    &reader,
                                    policy.as_ref(),
                                )
                            })
                        })
                        .await;
                    wait.log(
                        name,
                        &self.key,
                        answer.as_ref().is_ok_and(|reply| reply.saved),
                    );
                    answer
                } else {
                    crate::memory_tool::call_with_keeper(
                        Shared {
                            db: db.as_ref(),
                            timing: &mut *timing,
                            waited: false,
                        },
                        &who,
                        input,
                        ordinal,
                        &reader,
                        policy.as_ref(),
                    )
                };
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
                // Any other query would wait for a reader only to learn that
                // it names no ids, and then wait again to search.
                if crate::search::may_answer_by_ids(input) {
                    let store = Arc::clone(&db);
                    let (db, scope, input) = (Arc::clone(&db), Arc::clone(&scope), input.clone());
                    let (by_ids, stamps) = on_blocking_thread(move || {
                        db.with_search_reader(|conn, _| {
                            let mut stamps = crate::tool_timing::Stamps::default();
                            stamps.mark("ids_wait");
                            let answer =
                                crate::search::by_ids_shown(conn, &scope.scope(None), &input);
                            stamps.mark("ids");
                            (answer, stamps)
                        })
                    })
                    .await;
                    timing.append(&stamps);
                    if let Some(answer) = by_ids {
                        let (text, shown) = answer?;
                        // A fork's call changes nothing, and this session
                        // hasn't read its answer.
                        if !fork && !shown.is_empty() {
                            let key = self.key.clone();
                            on_blocking_thread(move || {
                                store.with_connection(|conn| {
                                    crate::moved_numbers::shown_in_answer(
                                        conn,
                                        &key.harness,
                                        &key.session,
                                        &shown,
                                        &[],
                                    );
                                });
                            })
                            .await;
                        }
                        return Ok(text);
                    }
                }
                // Embed once, without holding the main reader over the request.
                let query = input.get("query").and_then(Value::as_str).unwrap_or("");
                let mut limited_by = None;
                let mut pinned = None;
                let mut ahead = None;
                let (embedded, meaning_note) = match &settings.embedding {
                    Some(provider)
                        if crate::search::needs_embedding(
                            input,
                            settings.memory_enabled,
                            settings.git_commits_enabled,
                        ) =>
                    {
                        let embed = provider.search_query_outcome(query.trim());
                        let vector = if crate::search::searches_messages(input) {
                            let pin = async {
                                let start = std::time::Instant::now();
                                (self.pin_search(client, settings, query.trim()).await, start)
                            };
                            tokio::pin!(embed, pin);
                            tokio::select! {
                                biased;
                                (vector, outcome) = &mut embed => {
                                    timing.mark_detail("embed", outcome);
                                    if !matches!(vector, Err(crate::embedding::SearchFailure::Budget(_))) {
                                        let (result, _) = pin.await;
                                        result.stamp(timing);
                                        pinned = Some(result);
                                    }
                                    vector
                                }
                                (result, pin_start) = &mut pin => {
                                    if let Some(detail) = result.detail() {
                                        let mut stamps = crate::tool_timing::Stamps::default();
                                        stamps.mark_detail("pin", detail);
                                        timing.append_ahead(pin_start, &stamps);
                                    }
                                    ahead = start_message_words(&db, &scope, input, result.pool.is_some());
                                    pinned = Some(result);
                                    let (vector, outcome) = embed.await;
                                    timing.mark_detail("embed", outcome);
                                    vector
                                }
                            }
                        } else {
                            let (vector, outcome) = embed.await;
                            timing.mark_detail("embed", outcome);
                            vector
                        };
                        match vector {
                            Ok(vector) => (
                                Some((vector, provider.model_id(), provider.chunk_model_id())),
                                None,
                            ),
                            Err(crate::embedding::SearchFailure::Budget(limit)) => {
                                limited_by = Some(limit);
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
                    limited_by,
                    pinned,
                    ahead,
                    input,
                    fork,
                    timing,
                )
                .await
            }
            "ctx_note" => {
                let db = self.db.as_ref().ok_or("ctx_note needs the context store")?;
                let project = self.project.as_ref().map(|project| project.id.clone());
                let scope = crate::context_db::NoteScope {
                    harness: self.key.harness.clone(),
                    session: self.key.session.clone(),
                    project: project.clone().filter(|project| {
                        !self.personal()
                            || input.get("action").and_then(Value::as_str) == Some("write")
                            || db.with_connection(|conn| {
                                crate::personal::projects::unmanaged(conn, project)
                            })
                    }),
                };
                let anchor = self.index.entries().last().map(|entry| entry.ordinal);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_millis() as i64);
                let answer = if crate::notes::writes(input) {
                    let mut wait = crate::tool_write::Wait::default();
                    let answer = wait
                        .transaction(|| {
                            crate::notes::run_with_begin(
                                db,
                                &scope,
                                input,
                                anchor,
                                now,
                                crate::context_db::WriteBegin::Try,
                            )
                        })
                        .await;
                    wait.log(
                        name,
                        &self.key,
                        answer.as_ref().is_ok_and(|(_, saved)| *saved),
                    );
                    answer.map(|(text, _)| text)
                } else {
                    crate::notes::run(db, &scope, input, anchor, now)
                };
                if let (Ok(_), Some(project)) = (&answer, project) {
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
                crate::expand::run(
                    &reader,
                    &self.key,
                    self.limits,
                    input,
                    last_summarized,
                    self.counter(),
                    crate::expand::NumbersUnknown {
                        refused: &mut self.numbers_unknown_tags,
                        summarized,
                    },
                )
                .await
                .map_err(|error| tool_read_failure(error, reader.retry_remaining()))
            }
            other => Err(format!("unknown tool {other}")),
        }
    }

    async fn pin_search<C: RunnerClient>(
        &self,
        client: &C,
        settings: &Settings,
        query: &str,
    ) -> SearchPin {
        use crate::search::rerank::{self, Reranker};
        if settings.rerank == Reranker::Off || !rerank::is_prose_query(query) {
            return SearchPin::default();
        }
        match &settings.rerank {
            Reranker::Synapse(module) => match rerank::pin_synapse(
                module,
                tokio::time::Instant::now() + rerank::SYNAPSE_DEADLINE,
                |method| client.synapse_call(&self.key, module, method, serde_json::json!({})),
            )
            .await
            {
                Ok(pinned) => SearchPin {
                    pool: Some(rerank::POOL),
                    pinned: Some(pinned),
                    failure: None,
                },
                Err(failure) => SearchPin {
                    failure: Some(failure),
                    ..SearchPin::default()
                },
            },
            Reranker::Remote(remote) => SearchPin {
                pool: Some(remote.top_n),
                ..SearchPin::default()
            },
            Reranker::Off => SearchPin::default(),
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
        mut limited_by: Option<crate::spend::Limit>,
        pin: Option<SearchPin>,
        ahead: Option<crate::search::AwaitMessageWords>,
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
        let SearchPin {
            pool,
            pinned,
            failure,
        } = match (limited_by, pin) {
            (Some(_), _) => SearchPin::default(),
            (None, Some(pin)) => pin,
            (None, None) => {
                let pin = self.pin_search(client, settings, query).await;
                pin.stamp(timing);
                pin
            }
        };
        let mut skipped_note = match (&settings.rerank, failure) {
            (Reranker::Synapse(module), Some(failure)) => {
                failure.log(module);
                Some(failure.line())
            }
            _ => None,
        };
        let personal = self.personal();
        let prepare = |embedded: Option<(Vec<f32>, String, String)>, pool, ahead| {
            let (db, scope, input) = (Arc::clone(&db), Arc::clone(&scope), input.clone());
            on_blocking_thread(move || {
                db.with_search_reader(|conn, coverage| {
                    let mut stamps = crate::tool_timing::Stamps::default();
                    stamps.mark("read_wait");
                    let scope = scope.scope(embedded.as_ref().map(semantic));
                    let project_notes = !personal
                        || scope.project.is_some_and(|project| {
                            crate::personal::projects::unmanaged(conn, project)
                        });
                    let prepared = crate::search::prepare_with_project_notes(
                        conn,
                        coverage,
                        &scope,
                        &input,
                        pool,
                        ahead,
                        &mut stamps,
                        project_notes,
                    );
                    (prepared, stamps)
                })
            })
        };
        let (prepared, stamps) = prepare(embedded, pool, ahead).await;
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
                (Err(Skipped(reason)), Reranker::Remote(_))
                    if crate::spend::Limit::from_reason(&reason).is_some() =>
                {
                    // The initial pool may contain semantic hits. A budget
                    // refusal returns the same results as a keyword-only read.
                    limited_by = crate::spend::Limit::from_reason(&reason);
                    let (words, stamps) = prepare(None, None, None).await;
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
        let notices = match limited_by {
            Some(limit) => [Some(limit.notice()), None],
            None => [meaning_note, skipped_note.as_deref()],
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

    /// The transcript cut and head must describe the same confirmed view.
    /// `None` when it is unknown what the requests hold.
    fn search_applied_view(&self) -> Option<AppliedSearchView<'_>> {
        if self.newest_applied == 0 {
            return self.search_before_a_view();
        }
        let view = self.applied_copy()?;
        let rendered = self.rendered_view(Some(view))?;
        let is_applied = |candidate: &View| std::ptr::eq(candidate, view);
        let (cut, baseline) = if self.latest.as_ref().is_some_and(is_applied) {
            (self.cut, self.baseline.as_deref())
        } else {
            let before = self.unconfirmed.iter().find_map(|pending| {
                pending
                    .before
                    .latest
                    .as_ref()
                    .is_some_and(is_applied)
                    .then_some(&pending.before)
            })?;
            (before.cut, before.baseline.as_deref())
        };
        Some(AppliedSearchView {
            view: Some(rendered),
            cut,
            baseline,
        })
    }

    /// A chat whose runner has applied no view yet, such as a young one or a
    /// worker that has needed no clean-up: its requests hold the whole
    /// transcript. A first view that is still unconfirmed may be applied
    /// already, so only the messages it shows, too, are certain; its head
    /// is not. Nothing is known about a chat without a compaction runner,
    /// one that lost its view, or one whose host may start at a marker.
    fn search_before_a_view(&self) -> Option<AppliedSearchView<'_>> {
        if self.tools_only
            || self.suspended
            || self.latest_unknown
            || self.marker_possible
            || self.host_compaction.is_some()
        {
            return None;
        }
        Some(AppliedSearchView {
            view: self.rendered_view(self.latest.as_ref()),
            cut: self.latest.as_ref().and(self.cut),
            baseline: None,
        })
    }

    fn search_message_visibility(
        &self,
        view: Option<&View>,
        cut: Option<u64>,
    ) -> Option<crate::search::messages::Visibility> {
        use std::collections::{BTreeMap, BTreeSet};
        let mut cut = cut;
        let mut dropped = BTreeSet::new();
        let mut changed: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for edit in view.into_iter().flat_map(|view| &view.edits) {
            match &edit.op {
                EditOp::Cut { through } if cut.is_none() => {
                    // A restored view can name a cut without a saved ordinal.
                    // Without either, no transcript row is proven visible.
                    cut = Some(
                        self.index
                            .entries()
                            .iter()
                            .find(|entry| &entry.mid == through)?
                            .ordinal,
                    );
                }
                EditOp::Drop { mid, part: None } => {
                    dropped.insert(mid.as_str());
                }
                EditOp::Drop {
                    mid,
                    part: Some(part),
                } => {
                    changed.entry(mid).or_default().insert(part);
                }
                EditOp::Replace {
                    mid, part, field, ..
                } if field == "text" || field == "input" || field.starts_with("input.") => {
                    // Search indexes text and the words in tool arguments,
                    // not tool outputs or attachments. A trimmed result can
                    // still carry the original searchable arguments.
                    changed.entry(mid).or_default().insert(part);
                }
                _ => {}
            }
        }
        let mut visibility = crate::search::messages::Visibility::default();
        for entry in self.index.entries().iter().filter(|entry| {
            entry.ordinal > cut.unwrap_or(0) && !dropped.contains(entry.mid.as_str())
        }) {
            let changed = changed.get(entry.mid.as_str());
            visibility.record(entry, |part| {
                changed.is_some_and(|parts| parts.contains(part.id.as_str()))
            });
        }
        Some(visibility)
    }

    /// Search history and knowledge not already in the confirmed view.
    pub(super) fn search_scope<'a>(
        &'a self,
        settings: &Settings,
        empty: &'a std::collections::BTreeMap<i64, String>,
    ) -> crate::search::Scope<'a> {
        let root = self
            .project
            .as_ref()
            .map(|project| std::path::Path::new(&project.root));
        let applied = self.search_applied_view();
        let baseline = applied.as_ref().and_then(|applied| applied.baseline);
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
            cutoff: i64::MAX,
            visible_messages: applied.as_ref().and_then(|applied| {
                self.search_message_visibility(applied.view.as_deref(), applied.cut)
            }),
            visible_summaries: baseline
                .into_iter()
                .flat_map(|head| head.summary_items.iter())
                .filter(|item| item.tier == 1)
                .filter_map(|item| item.compartment_id.parse().ok())
                .collect(),
            seen: baseline.map_or(empty, |baseline| &baseline.seen),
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
        self.pre_user_unless(settings, text, now_ms, std::future::pending())
            .await
    }

    /// [`Self::pre_user`] for a caller that can leave: when `gone` completes,
    /// the search stops and the answer adds nothing.
    pub(crate) async fn pre_user_unless(
        &self,
        settings: &Settings,
        text: &str,
        now_ms: u64,
        gone: impl std::future::Future<Output = ()>,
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
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(crate::pre_user::AUTO_SEARCH_TIMEOUT_MS);
        // The reader runs on a thread of its own and outlives this future.
        // However this call ends, dropping `_waiting` stops it.
        let stop = Stop::at(deadline);
        let _waiting = stop.waiting();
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
            let (db, prompt, stop) = (db.clone(), prompt.clone(), stop.clone());
            // SQLite and its connections are synchronous. Keep both off
            // the session worker so the deadline can expire during the read.
            tokio::task::spawn_blocking(move || {
                let due = move || stop.is_due();
                db.with_search_reader_until(due.clone(), |conn, coverage| {
                    let scope = scope.scope(embedded.as_ref().map(semantic));
                    // An empty answer after an error is dropped if the
                    // search was cut short.
                    crate::search::auto_hits_until(conn, coverage, &scope, &prompt, &due)
                        .unwrap_or_default()
                })
            })
            .await
            .unwrap_or_else(|_| Some(Vec::new()))
        };
        let found = tokio::select! {
            biased;
            () = gone => return answer,
            found = tokio::time::timeout_at(deadline, search) => found.ok().flatten(),
        };
        // The reader can notice the deadline before this side does, and a
        // search can also end just after it. Both are too late, not empty.
        let Some(hits) = found.filter(|_| !stop.is_due()) else {
            tracing::info!(
                session = %self.key.session,
                "ck-mc: session: memory search took too long; the message has no hint"
            );
            return answer;
        };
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
        undo: &mut Option<MarkUndo>,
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
        let (mut kept_tags, mut over, mut missing, mut dropped) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut used = 0;
        let named = self.index.find_tags(&tags);
        let applied = self.applied_edits();
        for tag in tags {
            let Some((entry, part)) = named.get(tag) else {
                missing.push(tag);
                continue;
            };
            if applied.covers(&entry.mid, &part.id) {
                dropped.push(tag);
                continue;
            }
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
        if !dropped.is_empty() {
            answer.push_str(&format!(
                " Already dropped: {}. Use `ctx_expand` to recover these parts.",
                list(&dropped)
            ));
        }
        // The runner may index the call before invoking the tool. Its stored
        // arguments can differ from the invocation; only a call already used
        // by an earlier keep needs to wait for a new boundary.
        let after = Some(self.keep_boundary());
        if self.pending_keep.as_ref() != Some(&kept) || self.pending_keep_after != after {
            *undo = Some(MarkUndo::Keep {
                pending: self.pending_keep.replace(kept),
                after: std::mem::replace(&mut self.pending_keep_after, after),
            });
        }
        Ok(answer)
    }

    #[cfg(test)]
    pub(super) async fn ctx_reduce<C: RunnerClient>(
        &mut self,
        client: &C,
        input: &Value,
    ) -> Result<String, String> {
        self.queue_reduce(client, input, &mut None).await
    }

    async fn queue_reduce<C: RunnerClient>(
        &mut self,
        client: &C,
        input: &Value,
        undo: &mut Option<MarkUndo>,
    ) -> Result<String, String> {
        let Some(spec) = input
            .get("drop")
            .and_then(Value::as_str)
            .filter(|spec| !spec.is_empty())
        else {
            return Ok("Error: 'drop' must be provided as a string of tag numbers, for example {\"drop\": \"3-5,8\"}.".into());
        };
        let tags = match reduce::parse_tags(spec) {
            Ok(tags) => tags,
            Err(error) => return Ok(format!("Error: Invalid range syntax. {error}")),
        };
        // The bounded live index no longer holds compacted tags. Ask the raw
        // transcript for missing handles before classifying them as unknown.
        let live = self.index.find_tags(&tags);
        let missing: Vec<_> = tags
            .iter()
            .copied()
            .filter(|tag| live.get(*tag).is_none())
            .collect();
        // Numbers the runner already refused as unknown are never asked
        // for again (compaction contract W1.3, `numbers_unknown`).
        let refused: Vec<_> = missing
            .iter()
            .copied()
            .filter(|tag| self.numbers_unknown_tags.contains(tag))
            .collect();
        if !refused.is_empty() {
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
                    return Err(tool_read_failure(error, reader.retry_remaining()));
                }
            }
        };
        let mut named = live;
        named.find_in(&archived, &tags);
        let unknown: Vec<_> = tags
            .iter()
            .copied()
            .filter(|tag| named.get(*tag).is_none())
            .collect();
        if !unknown.is_empty() {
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
        let cut = self.cut.max(self.host_compaction_ordinal());
        let edited = self.edited(cut);
        let mut stamped = 0;
        let mut self_stamps = 0;
        let mut skipped = Vec::new();
        let mut summarized = Vec::new();
        let mut selected = Vec::new();
        let requested = tags.len();
        for tag in tags {
            let (entry, part) = named.get(tag).expect("all tags resolved");
            match reduce::classify_stamp(
                entry,
                part,
                cut,
                first,
                edited.covers(&entry.mid, &part.id),
                &self.queued,
            ) {
                reduce::Stamp::Queue(key) => {
                    selected.push(key);
                    stamped += 1;
                }
                reduce::Stamp::AcknowledgeOnly => stamped += 1,
                reduce::Stamp::Skip(reason) => skipped.push(format!("§{tag}§ {reason}")),
                reduce::Stamp::SelfCall => self_stamps += 1,
                reduce::Stamp::BeforeCut => summarized.push(tag),
            }
        }
        if !summarized.is_empty() && summarized.len() == requested {
            let conflicts = summarized
                .iter()
                .map(|tag| format!("§{tag}§ is from before compaction"))
                .collect::<Vec<_>>();
            return Ok(format!(
                "Error: Conflicting operations — {}.",
                conflicts.join("; ")
            ));
        }
        let mut stamps = Vec::new();
        for key in selected {
            if self.queued.insert(key.clone()) {
                self.app_projection.dirty.insert(key.0.clone());
                let previous = self
                    .app
                    .stamps
                    .insert(key.clone(), crate::app_read::now_ms());
                stamps.push((key, previous));
            }
        }
        if !stamps.is_empty() {
            *undo = Some(MarkUndo::Reduce {
                stamps,
                nudges: self.nudges.clone(),
            });
            self.nudges.reduced();
        }
        let mut answer = reduce::reply(stamped, self_stamps);
        if !skipped.is_empty() {
            if !answer.is_empty() {
                answer.push(' ');
            }
            answer.push_str(&format!("Skipped: {}.", skipped.join("; ")));
        }
        if answer.is_empty() {
            answer =
                "All requested tags were already queued or processed. No new action is needed."
                    .into();
        }
        if !summarized.is_empty() {
            answer.push_str(&format!(
                "\nSkipped (already summarized): {}.",
                list(&summarized)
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

#[derive(Default)]
struct SearchPin {
    pool: Option<usize>,
    pinned: Option<crate::search::rerank::Pinned>,
    failure: Option<crate::search::rerank::PinFailure>,
}

impl SearchPin {
    fn detail(&self) -> Option<&'static str> {
        if self.pinned.is_some() {
            Some("pinned")
        } else {
            self.failure.as_ref().map(|_| "skipped")
        }
    }

    fn stamp(&self, timing: &mut crate::tool_timing::ToolTiming) {
        if let Some(detail) = self.detail() {
            timing.mark_detail("pin", detail);
        }
    }
}

fn start_message_words(
    db: &Arc<ContextDb>,
    scope: &Arc<crate::search::OwnedScope>,
    input: &Value,
    reranked: bool,
) -> Option<crate::search::AwaitMessageWords> {
    let reader = db.try_spare_search_reader()?;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (scope, input) = (Arc::clone(scope), input.clone());
    #[cfg(test)]
    let words_hook = message_words_tests::take_hook();
    tokio::task::spawn_blocking(move || {
        let words = reader.read(|conn, coverage| {
            let start = std::time::Instant::now();
            let mut stamps = crate::tool_timing::Stamps::default();
            let words = crate::search::read_message_words(
                conn,
                coverage,
                &scope.scope(None),
                &input,
                reranked,
                &mut stamps,
            )
            .ok();
            #[cfg(test)]
            if let Some(hook) = words_hook {
                hook(reranked);
            }
            (words, start, stamps)
        });
        let _ = sender.send(words);
    });
    Some(Box::new(move |stamps| {
        // The worker already reserved a place. A closed channel (including
        // a panicked worker) means the main reader must do the word reads.
        let result = receiver.blocking_recv();
        stamps.mark("words_wait");
        let (words, start, ahead) = result.ok().flatten()?;
        stamps.append_ahead(start, &ahead);
        words
    }))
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
        SearchFailure::Budget(limit) => limit.notice(),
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

/// The shared connection as one `ctx_memory` call takes it, once or several
/// times. The stamps separate waiting for it from the call's own work.
struct Shared<'a> {
    db: &'a crate::context_db::ContextDb,
    timing: &'a mut crate::tool_timing::ToolTiming,
    waited: bool,
}

impl page::Store for Shared<'_> {
    fn with<T>(&mut self, work: impl FnOnce(&mut rusqlite::Connection) -> T) -> T {
        if std::mem::replace(&mut self.waited, true) {
            self.timing.mark("memory");
        }
        self.db.with_connection(|conn| {
            self.timing.mark("write_wait");
            work(conn)
        })
    }
}
