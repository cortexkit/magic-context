//! Composed reader handoff and tools admitted by one keeper attempt.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_tool_provider::catalog::{composition_digest, CatalogRequest, SystemTextItem};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use tokio::time::Instant;

use super::bench::Settings as BenchSettings;
use super::lines::Lines;
use super::session::{display, record_revision, Key, Pass, Session};
use crate::catalog::{self, Preset};
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::dreamer::lab::{self, facts, frozen, git, verdicts};
use crate::dreamer::plan::{self, ReaderTool};
use crate::dreamer::ChildRouteMiss;
use crate::embedding::Provider;
use crate::route::Route;
use crate::search::lab::{self as search, History, PersonSnapshot};
use crate::summary::run::PlanRun;

pub(super) struct Handoff<'a> {
    reader: &'a str,
    tools: Vec<ReaderTool>,
    pub(super) guidance: String,
}

pub(super) async fn reader_handoff<'a, C: RunnerClient>(
    client: &C,
    child: &Child,
    reader: &'a str,
) -> Result<Handoff<'a>, String> {
    let preset = plan::reader_preset();
    let answer = if reader == lab::AFT_PROVIDER {
        client
            .lab_tool_catalog(
                child,
                reader,
                &CatalogRequest::default()
                    .with_preset(preset)
                    .with_system_text(SystemTextItem::default().with_preset(preset)),
            )
            .await
    } else {
        client.tool_catalog(child, reader, Some(preset)).await
    }
    .map_err(display)?;
    let tools = plan::reader_tools(reader, &answer)?;
    let guidance = if reader == lab::AFT_PROVIDER {
        lab::reader_guidance(reader, preset, &answer, &tools)?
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
        if self.reader == crate::MODULE_ID
            || self
                .tools
                .iter()
                .any(|reader| own.iter().any(|tool| tool.name == reader.name))
        {
            return Err("the reader and keeper tool lists overlap".into());
        }
        let providers = BTreeMap::from([
            (self.reader, lab::composition_tools(self.tools.clone())),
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
            "system_text_items":[{"provider":crate::MODULE_ID,"preset":preset,"params":{catalog::DREAMER_TEXT_PARAM:system}}],
            "tool_items":[{"provider":self.reader,"preset":plan::reader_preset(),"params":{}},
                          {"provider":crate::MODULE_ID,"preset":preset,"params":{}}]
        });
        Ok(PlanRun {
            plan: plan.as_object().expect("keeper plan object").clone(),
            max_steps: lab::UNCAPPED_STEPS,
        })
    }
}

static CHILDREN: LazyLock<Mutex<HashMap<String, Arc<Attempt>>>> = LazyLock::new(Mutex::default);

pub(crate) fn current(route: &Route) -> Result<Arc<Attempt>, ChildRouteMiss> {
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
        CHILDREN
            .lock()
            .expect("keeper child registry")
            .remove(&self.0.child.session.session);
    }
}

pub(crate) struct Attempt {
    child: Child,
    db: Arc<ContextDb>,
    pass: Arc<Pass>,
    key: Key,
    route: Value,
    definitions: Vec<Value>,
    history: History,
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
        Ok(Registered(self.clone()))
    }

    pub(crate) fn definitions(&self) -> &[Value] {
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

    pub(crate) async fn tool(
        self: Arc<Self>,
        session: &SessionRef,
        name: &str,
        args: Value,
    ) -> Result<String, String> {
        if !self.matches_session(session) {
            return Err("this keeper child is no longer current".into());
        }
        {
            let _current = self.admit()?;
            self.called_tool.store(true, Ordering::Release);
        }
        let deadline = self.deadline.min(Instant::now() + frozen::SEARCH_LIMIT);
        let embedded = if matches!(name, "memory_search" | "history_search") {
            tokio::time::timeout_at(
                deadline,
                lab::embed(self.embedding.as_ref(), lab::query_text(&args)),
            )
            .await
            .map_err(display)?
        } else {
            None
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
        let name = name.to_owned();
        let work = tokio::task::spawn_blocking(move || match name.as_str() {
            "submit" => self.submit(args),
            "memory_search" => self.memory_search(&args, lab::semantic(&embedded), deadline),
            "history_search" => self.history_search(&args, lab::semantic(&embedded), deadline),
            "history_read" => self.history_read(&args, deadline),
            _ => Err(format!("unknown keeper tool {name}")),
        });
        tokio::time::timeout_at(deadline, work)
            .await
            .map_err(display)?
            .map_err(display)?
    }

    fn memory_search(
        &self,
        args: &Value,
        semantic: Option<crate::search::sources::Semantic<'_>>,
        deadline: Instant,
    ) -> Result<String, String> {
        let (text, revisions) = self.db.with_connection(|conn| {
            frozen::search_with_limit(
                conn,
                deadline.saturating_duration_since(Instant::now()),
                "memory_search timed out",
                |conn| {
                    let snapshot = conn.unchecked_transaction().map_err(display)?;
                    let (text, ids) = search::memory_search_served(
                        &snapshot,
                        &self.pass.project,
                        args,
                        semantic,
                        &self.memory_reader,
                    )?;
                    let revisions = ids
                        .into_iter()
                        .map(|id| {
                            snapshot
                                .query_row(
                                    "SELECT revision FROM memories WHERE id=?1",
                                    [id],
                                    |row| Ok((id, row.get(0)?)),
                                )
                                .map_err(display)
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    Ok((text, revisions))
                },
            )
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
        let result = self.db.with_connection(|conn| {
            let people = PersonSnapshot::build(conn, &self.history, || Instant::now() >= deadline)?;
            self.history
                .prepare(conn, args, semantic, None, false, &people.index)
        })?;
        drop(self.admit()?);
        Ok(result
            .render(
                &self.history.scope,
                None,
                false,
                created,
                |_| "",
                "disabled",
            )
            .text)
    }

    fn history_read(&self, args: &Value, deadline: Instant) -> Result<String, String> {
        let result = self.db.with_connection(|conn| {
            frozen::search_with_limit(
                conn,
                deadline.saturating_duration_since(Instant::now()),
                "history_read timed out",
                |conn| search::history_read(conn, &self.pass.project, &self.history.scope, args),
            )
        })?;
        let _current = self.admit()?;
        let mut opened = self.opened.lock().expect("opened keeper history");
        opened.extend(result.opened);
        opened.extend(result.opened_person);
        Ok(result.text)
    }

    fn submit(&self, input: Value) -> Result<String, String> {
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
            match self.save_verdict(item, &mut current) {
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
        let remaining = self.db.with_connection(|conn| conn.query_row(
            "SELECT COUNT(*) FROM keeper_session_memories m WHERE m.run_id=?1 AND m.session_index=?2 AND m.shown=1
                AND NOT EXISTS (SELECT 1 FROM keeper_verdicts v WHERE v.run_id=m.run_id AND v.session_index=m.session_index AND v.memory_id=m.memory_id)",
            params![self.key.run,self.key.index],|r| r.get::<_,i64>(0),
        ).map_err(display))?;
        drop(self.admit()?);
        if accepted.is_empty() && replaced.is_empty() && saved_facts == 0 {
            return Err(json!({"refused":errors,"remaining":remaining}).to_string());
        }
        Ok(json!({"saved":accepted,"replaced":replaced,"facts_saved":saved_facts,"refused":errors,"remaining":remaining}).to_string())
    }

    fn save_verdict(
        &self,
        item: &Value,
        current: &mut Option<Lines>,
    ) -> Result<(i64, bool), String> {
        let id = item["id"]
            .as_i64()
            .filter(|id| self.ids.contains(id))
            .ok_or_else(|| format!("memory {} is outside the shown set", item["id"]))?;
        self.db.with_connection(|conn| {
            let opened = self.opened.lock().expect("opened keeper history");
            verdicts::check_keeper(
                item,
                &self.ids,
                chrono::Local::now().date_naive(),
                &|reference| {
                    let reference = match reference {
                        verdicts::HistoryRef::Citation(citation) => Some(
                            self.history
                                .scope
                                .citation(conn, &self.pass.project, citation)?,
                        ),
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
