//! Composed reader handoff and tools admitted by one keeper attempt.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_tool_provider::catalog::composition_digest;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use tokio::time::Instant;

use super::bench::Settings as BenchSettings;
use super::lines::Lines;
use super::session::{display, record_revision, Key, Pass, Session};
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::dreamer::lab::{self, facts, frozen, git, verdicts};
use crate::dreamer::plan::{self, Reader, ReaderTool};
use crate::dreamer::ChildRouteMiss;
use crate::embedding::Provider;
use crate::route::Route;
use crate::search::lab::{
    self as search, History, HistoryCopy, HistorySearchTiming, SharedCopy, Stop,
};
use crate::search::messages::Coverage;
use crate::summary::run::PlanRun;
use mc_ports::catalog_definition::{Preset, DREAMER_TEXT_PARAM};

pub(super) struct Handoff<'a> {
    reader: &'a Reader,
    tools: Vec<ReaderTool>,
    pub(super) guidance: String,
}

pub(super) async fn reader_handoff<'a, C: RunnerClient>(
    client: &C,
    child: &Child,
    reader: &'a Reader,
    deadline: Instant,
) -> Result<Handoff<'a>, String> {
    let provider = reader.provider();
    let answer = if provider == lab::AFT_PROVIDER {
        reader.guided_catalog(client, child, Some(deadline)).await
    } else {
        reader.catalog(client, child, Some(deadline)).await
    }
    .map_err(display)?;
    let tools = plan::reader_tools(provider, &answer)?;
    let guidance = if provider == lab::AFT_PROVIDER {
        lab::reader_guidance(provider, plan::reader_preset(), &answer, &tools)?
            .0
            .into()
    } else {
        String::new()
    };
    Ok(Handoff {
        reader,
        tools,
        guidance,
    })
}

impl Handoff<'_> {
    pub(super) fn plan(&self, system: &str, definitions: &[Value]) -> Result<PlanRun, String> {
        let own: Vec<_> = definitions
            .iter()
            .map(|tool| ReaderTool {
                name: tool["name"].as_str().expect("keeper tool name").into(),
                capabilities: Vec::new(),
            })
            .collect();
        if self.reader.provider() == crate::MODULE_ID
            || self
                .tools
                .iter()
                .any(|reader| own.iter().any(|tool| tool.name == reader.name))
        {
            return Err("the reader and keeper tool lists overlap".into());
        }
        let providers = BTreeMap::from([
            (
                self.reader.provider(),
                lab::composition_tools(self.tools.clone()),
            ),
            (crate::MODULE_ID, lab::composition_tools(own)),
        ])
        .into_iter()
        .map(|(provider, tools)| json!({"provider":provider,"tools":tools}))
        .collect::<Vec<_>>();
        let composition = json!({"providers":providers,"step_transform_items":[]});
        let digest = composition_digest(&composition).map_err(display)?;
        let preset = Preset::Dreamer.as_str();
        let plan = json!({
            "composition":composition,"composition_digest":digest,"step_transform_items":[],
            "system_text_items":[{"provider":crate::MODULE_ID,"preset":preset,"params":{DREAMER_TEXT_PARAM:system}}],
            "tool_items":[self.reader.item(),
                          {"provider":crate::MODULE_ID,"preset":preset,"params":{}}]
        });
        Ok(PlanRun {
            plan: plan.as_object().expect("keeper plan object").clone(),
            max_steps: lab::UNCAPPED_STEPS,
        })
    }
}

static CHILDREN: LazyLock<Mutex<HashMap<String, Arc<Attempt>>>> = LazyLock::new(Mutex::default);

pub fn current(route: &Route) -> Result<Arc<Attempt>, ChildRouteMiss> {
    let children = CHILDREN.lock().expect("keeper child registry");
    let attempt = children
        .get(&route.session.session)
        .ok_or(ChildRouteMiss::Unregistered)?;
    if !attempt.matches_session(&route.session) {
        return Err(ChildRouteMiss::Session);
    }
    if route.workdir != attempt.child.project_root {
        return Err(ChildRouteMiss::Workdir);
    }
    Ok(attempt.clone())
}

pub(crate) struct Registered(Arc<Attempt>);

impl Drop for Registered {
    fn drop(&mut self) {
        *self.0.active.lock().expect("keeper attempt") = false;
        self.0.history_copy.close();
        CHILDREN
            .lock()
            .expect("keeper child registry")
            .remove(&self.0.child.session.session);
        self.0.db.keeper_session_stopped();
    }
}

pub struct Attempt {
    child: Child,
    db: Arc<ContextDb>,
    pass: Arc<Pass>,
    key: Key,
    route: Value,
    definitions: Vec<Value>,
    history: History,
    history_copy: SharedCopy,
    memories: frozen::Memories,
    embedding: Option<Provider>,
    memory_reader: crate::memory_profile::visibility::Reader,
    pack_digest: String,
    authorize: Option<crate::client::DispatchCheck>,
    bench: Option<Arc<BenchSettings>>,
    deadline: Instant,
    active: Mutex<bool>,
    called_tool: AtomicBool,
    opened: Mutex<BTreeSet<String>>,
    pub(super) ids: Vec<i64>,
}

const HISTORY_SEARCH_TIMEOUT: &str = "history_search timed out";

/// Stamps from the blocking reader, also visible if the caller times out
/// before that reader returns.
#[derive(Default)]
pub struct ReadTiming(Mutex<ReadStamps>);

#[derive(Default)]
struct ReadStamps {
    waiting: Option<Instant>,
    reading: Option<Instant>,
    finished: Option<Instant>,
}

impl ReadTiming {
    pub fn durations(&self) -> Option<(Duration, Duration)> {
        let stamps = self.0.lock().expect("keeper read timing");
        let waiting = stamps.waiting?;
        let finished = stamps.finished.unwrap_or_else(Instant::now);
        let reading = stamps.reading.unwrap_or(finished);
        Some((reading - waiting, finished - reading))
    }
}

struct HistorySteps {
    started: Instant,
    embed: Duration,
    copy_wait: Duration,
    reader_wait: Duration,
    /// Bringing the review's copy of the history level with the store.
    prepare: Duration,
    /// The copy's size: the person's messages and the summaries' words.
    copy_bytes: (usize, usize),
    lanes: HistorySearchTiming,
    render: Duration,
}

impl HistorySteps {
    fn new(started: Instant, deadline: Instant) -> Self {
        Self {
            started,
            embed: Duration::ZERO,
            copy_wait: Duration::ZERO,
            reader_wait: Duration::ZERO,
            prepare: Duration::ZERO,
            copy_bytes: (0, 0),
            lanes: HistorySearchTiming::new(deadline.into_std()),
            render: Duration::ZERO,
        }
    }

    fn log(&self, session: &SessionRef) {
        let elapsed = self.started.elapsed();
        if elapsed > Duration::from_secs(2) {
            tracing::warn!(
                target: "mc_module::dreamer::tasks::keeper::tools",
                op = "history_search",
                session = session.session.as_str(),
                caller = session.runner.as_str(),
                elapsed_ms = elapsed.as_millis(),
                embed_ms = self.embed.as_millis(),
                copy_wait_ms = self.copy_wait.as_millis(),
                reader_wait_ms = self.reader_wait.as_millis(),
                prepare_ms = self.prepare.as_millis(),
                people_bytes = self.copy_bytes.0,
                word_bytes = self.copy_bytes.1,
                fts_ms = self.lanes.fts.as_millis(),
                vector_ms = self.lanes.vector.as_millis(),
                render_ms = self.render.as_millis(),
                "ck-mc slow tool steps"
            );
        }
    }
}

impl Attempt {
    pub(super) fn new(
        session: &Session,
        child: Child,
        route: Value,
        definitions: Vec<Value>,
        history: History,
        memories: frozen::Memories,
        ids: Vec<i64>,
    ) -> Self {
        Self {
            child,
            db: session.db.clone(),
            pass: session.pass.clone(),
            key: session.key.clone(),
            route,
            definitions,
            history,
            history_copy: SharedCopy::new(HistoryCopy::default()),
            memories,
            embedding: session.embedding(),
            memory_reader: session.memory_reader(),
            pack_digest: session.pack_digest().to_owned(),
            authorize: session.authority(),
            bench: session.bench.clone(),
            deadline: session.deadline,
            active: Mutex::new(false),
            called_tool: AtomicBool::new(false),
            opened: Mutex::default(),
            ids,
        }
    }

    pub(crate) fn register(self: &Arc<Self>, child: &Child) -> Result<Registered, String> {
        if child.session != self.child.session
            || child.project_root != self.child.project_root
            || Instant::now() >= self.deadline
        {
            return Err("the keeper attempt expired before dispatch".into());
        }
        let mut active = self.active.lock().expect("keeper attempt");
        let mut children = CHILDREN.lock().expect("keeper child registry");
        let id = child.session.session.clone();
        if children.contains_key(&id) {
            return Err("keeper child already registered".into());
        }
        *active = true;
        children.insert(id, self.clone());
        self.db.keeper_session_started();
        Ok(Registered(self.clone()))
    }

    pub fn definitions(&self) -> &[Value] {
        &self.definitions
    }

    pub(crate) fn called_tool(&self) -> bool {
        self.called_tool.load(Ordering::Acquire)
    }

    fn matches_session(&self, session: &SessionRef) -> bool {
        let child = &self.child.session;
        // Model Runner's ToolProviderRoutePolicy::bind uses the `runner` harness
        // for tool-only providers, even when the child runs in its `broca` harness.
        session.runner == child.runner
            && session.session == child.session
            && (session.harness == child.harness
                || (child.runner == "broca"
                    && child.harness == "broca"
                    && session.harness == "runner"))
    }

    fn admit(&self) -> Result<std::sync::MutexGuard<'_, bool>, String> {
        let active = self.active.lock().expect("keeper attempt");
        if *active
            && Instant::now() < self.deadline
            && self.authorize.as_ref().is_none_or(|authorize| authorize())
        {
            Ok(active)
        } else {
            Err("this keeper child is no longer current".into())
        }
    }

    pub async fn tool(
        self: Arc<Self>,
        session: &SessionRef,
        name: &str,
        args: Value,
        read_timing: Option<Arc<ReadTiming>>,
    ) -> Result<String, String> {
        if !self.matches_session(session) {
            return Err("this keeper child is no longer current".into());
        }
        {
            let _current = self.admit()?;
            self.called_tool.store(true, Ordering::Release);
        }
        let started = Instant::now();
        let deadline = self.deadline.min(started + frozen::SEARCH_LIMIT);
        let mut history_steps =
            (name == "history_search").then(|| HistorySteps::new(started, deadline));
        let embedded = if matches!(name, "memory_search" | "history_search") {
            // Embedding has the same deadline as the SQL and does not lease a reader.
            let embedded = tokio::time::timeout_at(
                deadline,
                lab::embed(self.embedding.as_ref(), lab::query_text(&args)),
            )
            .await;
            if let Some(steps) = history_steps.as_mut() {
                steps.embed = started.elapsed();
                if embedded.is_err() {
                    steps.log(session);
                }
            }
            embedded.map_err(|_| format!("{name} timed out"))?
        } else {
            lab::QueryEmbedding::default()
        };
        if name == "git_read" {
            let request: git::Request = serde_json::from_value(args).map_err(display)?;
            let checkout = request
                .checkout
                .as_deref()
                .ok_or("git_read requires checkout")?;
            let line = self
                .pass
                .lines
                .shown
                .iter()
                .find(|line| line.name == checkout)
                .ok_or("git_read requires a shown checkout")?;
            let reply = tokio::time::timeout_at(deadline, async {
                match &self.bench {
                    Some(bench) => {
                        request
                            .read_excluding(&line.worktree, &bench.excluded_paths)
                            .await
                    }
                    None => request.read(&line.worktree).await,
                }
            })
            .await
            .map_err(display)??;
            drop(self.admit()?);
            return Ok(reply);
        }
        let limited_by = embedded.limited_by;
        let name = name.to_owned();
        let work = tokio::task::spawn_blocking(move || match name.as_str() {
            "submit" => self.submit(args, deadline),
            "memory_search" => self.memory_search(
                &args,
                lab::semantic(&embedded),
                deadline,
                read_timing.as_deref(),
            ),
            "history_search" => {
                let mut steps = history_steps.expect("history search timing");
                let result = self.history_search(
                    &args,
                    lab::semantic(&embedded),
                    deadline,
                    &mut steps,
                    read_timing.as_deref(),
                );
                steps.log(&self.child.session);
                result
            }
            "history_read" => self.history_read(&args, deadline, read_timing.as_deref()),
            _ => Err(format!("unknown keeper tool {name}")),
        });
        tokio::time::timeout_at(deadline, work)
            .await
            .map_err(display)?
            .map_err(display)?
            .map(|answer| crate::spend::with_notice(answer, limited_by))
    }

    fn read_until<T>(
        &self,
        deadline: Instant,
        timed_out: &str,
        timing: Option<&ReadTiming>,
        read: impl FnOnce(&Connection, &mut Coverage) -> Result<T, String>,
    ) -> Result<T, String> {
        if let Some(timing) = timing {
            timing.0.lock().expect("keeper read timing").waiting = Some(Instant::now());
        }
        let result = self
            .db
            .with_keeper_search_reader_until(deadline.into_std(), |conn, coverage| {
                if let Some(timing) = timing {
                    timing.0.lock().expect("keeper read timing").reading = Some(Instant::now());
                }
                frozen::search_until(conn, deadline.into_std(), timed_out, |conn| {
                    read(conn, coverage)
                })
            })
            .unwrap_or_else(|| {
                Err(if Instant::now() >= deadline {
                    timed_out.into()
                } else {
                    "keeper search reader unavailable".into()
                })
            });
        if let Some(timing) = timing {
            timing.0.lock().expect("keeper read timing").finished = Some(Instant::now());
        }
        result
    }

    fn memory_search(
        &self,
        args: &Value,
        semantic: Option<crate::search::sources::Semantic<'_>>,
        deadline: Instant,
        timing: Option<&ReadTiming>,
    ) -> Result<String, String> {
        let (text, revisions) =
            self.read_until(deadline, "memory_search timed out", timing, |conn, _| {
                // Hits and their revisions must describe the same reader snapshot.
                let (text, ids) = search::memory_search_served(
                    conn,
                    &self.pass.project,
                    args,
                    semantic,
                    &self.memory_reader,
                )?;
                let revisions = ids
                    .into_iter()
                    .map(|id| {
                        conn.query_row("SELECT revision FROM memories WHERE id=?1", [id], |row| {
                            Ok((id, row.get(0)?))
                        })
                        .map_err(display)
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                Ok((text, revisions))
            })?;
        self.write_while_current(|tx| {
            for (id, revision) in revisions {
                record_revision(tx, &self.key, id, revision)?;
            }
            Ok(text)
        })
    }

    fn write_while_current<T>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.db.with_connection(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(display)?;
            // A cancellation can wait only for the short write, not the
            // evidence or search reads that precede it.
            let _current = self.admit()?;
            if !crate::attribution::child_may_publish(&tx, &self.child.session, false)
                .map_err(display)?
            {
                return Err("the keeper's input was deleted".into());
            }
            let answer = work(&tx)?;
            if Instant::now() >= self.deadline {
                return Err("this keeper child is no longer current".into());
            }
            tx.commit().map_err(display)?;
            Ok(answer)
        })
    }

    fn history_search(
        &self,
        args: &Value,
        semantic: Option<crate::search::sources::Semantic<'_>>,
        deadline: Instant,
        steps: &mut HistorySteps,
        timing: Option<&ReadTiming>,
    ) -> Result<String, String> {
        let created = args
            .get("about_memory")
            .map(|id| {
                id.as_i64()
                    .and_then(|id| self.memories.created.get(&id).copied())
                    .ok_or("about_memory must name a memory in your set")
            })
            .transpose()?
            .filter(|created| *created != 0);
        let stop = Stop {
            deadline: deadline.into_std(),
            message: HISTORY_SEARCH_TIMEOUT,
        };
        let waiting = Instant::now();
        // Wait for the copy before taking a reader: a search that waits for
        // another one needs none, and the copy is never level with a snapshot
        // older than the one it was used with last.
        let prepared = self.history_copy.with(stop, |copy| {
            steps.copy_wait = waiting.elapsed();
            let waiting = Instant::now();
            let prepared = self.read_until(
                deadline,
                HISTORY_SEARCH_TIMEOUT,
                timing,
                |conn, coverage| {
                    steps.reader_wait = waiting.elapsed();
                    let started = Instant::now();
                    let level = copy.sync(conn, &self.history, stop);
                    steps.prepare = started.elapsed();
                    steps.copy_bytes = copy.bytes();
                    level?;
                    copy.search(stop, |copy| {
                        self.history.prepare_for_keeper(
                            conn,
                            args,
                            semantic,
                            copy,
                            coverage,
                            &mut steps.lanes,
                        )
                    })
                },
            );
            if steps.reader_wait.is_zero() {
                steps.reader_wait = waiting.elapsed();
            }
            prepared
        });
        if steps.copy_wait.is_zero() {
            steps.copy_wait = waiting.elapsed();
        }
        let prepared = prepared?;
        drop(self.admit()?);
        let started = Instant::now();
        let result = prepared.render(
            &self.history.scope,
            None,
            false,
            created,
            |_| "",
            "disabled",
        );
        steps.render = started.elapsed();
        if Instant::now() >= deadline {
            return Err(HISTORY_SEARCH_TIMEOUT.into());
        }
        Ok(result.text)
    }

    #[cfg(test)]
    pub(super) fn history_copy(&self) -> &SharedCopy {
        &self.history_copy
    }

    #[cfg(test)]
    pub(super) fn history_search_until_for_test(
        &self,
        args: &Value,
        deadline: Instant,
    ) -> Result<String, String> {
        self.history_search(
            args,
            None,
            deadline,
            &mut HistorySteps::new(Instant::now(), deadline),
            None,
        )
    }

    fn history_read(
        &self,
        args: &Value,
        deadline: Instant,
        timing: Option<&ReadTiming>,
    ) -> Result<String, String> {
        let result = self.read_until(deadline, "history_read timed out", timing, |conn, _| {
            search::history_read(conn, &self.pass.project, &self.history.scope, args)
        })?;
        let _current = self.admit()?;
        let mut opened = self.opened.lock().expect("opened keeper history");
        opened.extend(result.opened);
        opened.extend(result.opened_person);
        Ok(result.text)
    }

    fn submit(&self, input: Value, deadline: Instant) -> Result<String, String> {
        let fields = input
            .as_object()
            .filter(|fields| {
                !fields.is_empty()
                    && fields
                        .keys()
                        .all(|key| matches!(key.as_str(), "facts" | "verdicts"))
            })
            .ok_or("submit needs verdicts, facts, or both")?;
        let list = |name| -> Result<&[Value], String> {
            fields
                .get(name)
                .map(|items| {
                    items
                        .as_array()
                        .filter(|items| !items.is_empty())
                        .map(Vec::as_slice)
                        .ok_or_else(|| format!("{name} must be a nonempty array"))
                })
                .transpose()
                .map(|list| list.unwrap_or_default())
        };
        let verdicts = list("verdicts")?;
        let facts = list("facts")?;
        let mut current = None;
        let mut accepted = Vec::new();
        let mut replaced = Vec::new();
        let mut errors = Vec::new();
        for item in verdicts {
            let id = item["id"].as_i64();
            match self.save_verdict(item, &mut current, deadline) {
                Ok((id, true)) => replaced.push(id),
                Ok((id, false)) => accepted.push(id),
                Err(error) => errors.push(json!({"id":id,"error":error})),
            }
        }
        let mut saved_facts = 0;
        for item in facts {
            match self.save_fact(item) {
                Ok(()) => saved_facts += 1,
                Err(error) => errors.push(json!({"fact":item["subject"],"error":error})),
            }
        }
        let remaining = self.read_until(deadline, "submit timed out", None, |conn, _| conn.query_row(
            "SELECT COUNT(*) FROM keeper_session_memories m WHERE m.run_id=?1 AND m.session_index=?2 AND m.shown=1
                AND NOT EXISTS (SELECT 1 FROM keeper_verdicts v WHERE v.run_id=m.run_id AND v.session_index=m.session_index AND v.memory_id=m.memory_id)",
            params![self.key.run,self.key.index],|r| r.get::<_,i64>(0),
        ).map_err(display))?;
        drop(self.admit()?);
        let reply = submit_reply(&accepted, &replaced, saved_facts, &errors, remaining);
        if accepted.is_empty() && replaced.is_empty() && saved_facts == 0 {
            return Err(reply);
        }
        Ok(reply)
    }

    fn save_verdict(
        &self,
        item: &Value,
        current: &mut Option<Lines>,
        deadline: Instant,
    ) -> Result<(i64, bool), String> {
        let id = item["id"]
            .as_i64()
            .filter(|id| self.ids.contains(id))
            .ok_or_else(|| format!("memory {} is outside the shown set", item["id"]))?;
        let mut item = item.clone();
        self.read_until(deadline, "submit timed out", None, |conn, _| {
            let opened = self.opened.lock().expect("opened keeper history").clone();
            verdicts::check_keeper(
                &mut item,
                &self.ids,
                chrono::Local::now().date_naive(),
                &|reference| {
                    let reference = match reference {
                        verdicts::HistoryRef::Citation(citation) => {
                            Some(self.history.scope.verdict_citation(
                                conn,
                                &self.pass.project,
                                citation,
                            )?)
                        }
                        verdicts::HistoryRef::Fact(_) => unreachable!("checking a keeper verdict"),
                        verdicts::HistoryRef::Origin(id) => {
                            self.memories.origins.get(&id).map(|(session, origin)| {
                                origin.reference(&self.history.scope, session)
                            })
                        }
                    };
                    let opened = reference
                        .as_ref()
                        .is_some_and(|reference| opened.contains(reference));
                    Ok((reference, opened))
                },
            )
        })?;
        let mut watched = Vec::new();
        for evidence in item["evidence"]
            .as_array()
            .expect("validated keeper evidence")
        {
            if matches!(evidence["kind"].as_str(), Some("file" | "code")) {
                let reference = evidence["ref"]
                    .as_str()
                    .expect("validated keeper reference");
                let shown = if self.bench.is_some() {
                    &self.pass.lines.shown
                } else {
                    if current.is_none() {
                        *current = Some(
                            Lines::discover(&self.pass.folder, &self.pass.branches)
                                .map_err(|error| format!("file ref {reference:?}: {error}"))?,
                        );
                    }
                    &current.as_ref().expect("discovered lines").shown
                };
                let file = self.pass.mirror.watch(shown, reference)?;
                if !watched.contains(&file) {
                    watched.push(file);
                }
            }
        }
        self.write_while_current(|tx| {
            let replaces = tx.query_row("SELECT 1 FROM keeper_verdicts WHERE run_id=?1 AND session_index=?2 AND memory_id=?3",
                params![self.key.run,self.key.index,id],|r| r.get::<_,i64>(0)).optional().map_err(display)?.is_some();
            let saved = tx.execute("INSERT INTO keeper_verdicts(run_id,session_index,memory_id,survivor_id,verdict_json,route_json,watched_files_json)
              SELECT ?1,?2,?3,?4,?5,?6,?7 FROM keeper_session_memories m JOIN keeper_sessions s USING(run_id,session_index)
                 WHERE m.run_id=?1 AND m.session_index=?2 AND m.memory_id=?3 AND m.shown=1 AND s.status='started'
                 ON CONFLICT(run_id,session_index,memory_id) DO UPDATE SET survivor_id=excluded.survivor_id,
                   verdict_json=excluded.verdict_json,route_json=excluded.route_json,watched_files_json=excluded.watched_files_json",
                params![self.key.run,self.key.index,id,item["into"].as_i64(),item.to_string(),self.route.to_string(),json!(watched).to_string()]).map_err(display)?;
            if saved != 1 {
                return Err("this keeper child is no longer current".into());
            }
            Ok((id, replaces))
        })
    }

    fn save_fact(&self, item: &Value) -> Result<(), String> {
        let fact = facts::Fact::parse(item)?;
        fact.check(Some(chrono::Local::now().date_naive()))?;
        self.write_while_current(|tx| super::carried::save(tx, &self.key, &self.pack_digest, fact))
    }
}

/// What the model reads back from `submit`: plain lines it acts on to finish
/// its batch (what was saved, each refusal with its reason, what remains).
fn submit_reply(
    saved: &[i64],
    replaced: &[i64],
    facts: usize,
    refused: &[Value],
    remaining: i64,
) -> String {
    fn verdicts(label: &str, ids: &[i64]) -> String {
        let plural = if ids.len() == 1 { "" } else { "s" };
        let mut line = format!("{label} {} verdict{plural}", ids.len());
        if ids.len() <= 10 {
            line.push_str(": ");
            line.push_str(
                &ids.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        line.push('.');
        line
    }

    let mut lines = Vec::new();
    let saved_any = !saved.is_empty() || !replaced.is_empty() || facts > 0;
    if !saved_any {
        lines.push("Nothing was saved.".to_owned());
    }
    if !saved.is_empty() {
        lines.push(verdicts("Saved", saved));
    }
    if !replaced.is_empty() {
        lines.push(verdicts("Replaced", replaced));
    }
    if facts != 0 {
        let plural = if facts == 1 { "" } else { "s" };
        lines.push(format!("Saved {facts} fact{plural}."));
    }
    if !refused.is_empty() {
        lines.push(format!("Refused {}:", refused.len()));
        for refusal in refused {
            let subject = if let Some(id) = refusal.get("id") {
                format!("memory {id}")
            } else {
                format!("fact {}", refusal["fact"])
            };
            let error = refusal["error"].as_str().unwrap_or_default();
            lines.push(format!("- {subject}: {error}"));
        }
    }
    if remaining == 0 {
        lines.push("No memories still need a verdict.".to_owned());
        if saved_any && refused.is_empty() {
            lines.push(verdicts::SUBMIT_DONE.to_owned());
        }
    } else {
        let noun = if remaining == 1 { "memory" } else { "memories" };
        lines.push(format!(
            "{remaining} {noun} still need{} a verdict.",
            if remaining == 1 { "s" } else { "" }
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod submit_reply_tests {
    use super::*;

    #[test]
    fn mixed_submission_reports_each_result() {
        let refused = [
            json!({"id":4512,"error":"not in the shown set"}),
            json!({"fact":"Old name","error":"ref must not be blank"}),
        ];
        assert_eq!(
            submit_reply(&[12, 14], &[9], 1, &refused, 37),
            "Saved 2 verdicts: 12, 14.\nReplaced 1 verdict: 9.\nSaved 1 fact.\nRefused 2:\n- memory 4512: not in the shown set\n- fact \"Old name\": ref must not be blank\n37 memories still need a verdict."
        );
    }

    #[test]
    fn all_refused_reports_errors_and_remaining() {
        let refused = [json!({"id":null,"error":"missing id"})];
        assert_eq!(
            submit_reply(&[], &[], 0, &refused, 1),
            "Nothing was saved.\nRefused 1:\n- memory null: missing id\n1 memory still needs a verdict."
        );
    }

    #[test]
    fn lists_up_to_ten_ids_and_always_reports_zero_remaining() {
        let ten: Vec<i64> = (1..=10).collect();
        let eleven: Vec<i64> = (11..=21).collect();
        assert_eq!(
            submit_reply(&ten, &eleven, 0, &[], 0),
            "Saved 10 verdicts: 1, 2, 3, 4, 5, 6, 7, 8, 9, 10.\nReplaced 11 verdicts.\nNo memories still need a verdict.\nEvery verdict is recorded. Answer with the single word done."
        );
        assert_eq!(
            submit_reply(&eleven, &ten, 0, &[], 0),
            "Saved 11 verdicts.\nReplaced 10 verdicts: 1, 2, 3, 4, 5, 6, 7, 8, 9, 10.\nNo memories still need a verdict.\nEvery verdict is recorded. Answer with the single word done."
        );
    }

    #[test]
    fn submit_normalization_keeper_says_done_only_after_the_last_verdict() {
        let done = "Every verdict is recorded. Answer with the single word done.";
        assert!(!submit_reply(&[1], &[], 0, &[], 1).contains(done));
        assert!(submit_reply(&[2], &[], 0, &[], 0).ends_with(done));
        assert!(
            !submit_reply(&[], &[], 0, &[json!({"id":9,"error":"not in set"})], 0).contains(done)
        );
    }

    #[test]
    fn keeper_submit_done_waits_for_refused_replacement_or_fact() {
        let done = "Every verdict is recorded. Answer with the single word done.";
        for (refusal, replacements, facts) in [
            (
                json!({"id":1,"error":"checked must not be blank for keep"}),
                vec![1],
                0,
            ),
            (
                json!({"fact":"Old name","error":"ref must not be blank"}),
                vec![],
                1,
            ),
        ] {
            let reply = submit_reply(&[2], &[], 0, &[refusal], 0);
            assert!(
                reply.contains("Refused 1:") && reply.contains("No memories still need a verdict."),
                "{reply}"
            );
            assert!(!reply.contains(done), "{reply}");
            let settled = submit_reply(&[], &replacements, facts, &[], 0);
            assert!(settled.ends_with(done), "{settled}");
        }
    }
}
