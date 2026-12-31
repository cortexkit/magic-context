use std::collections::{BTreeMap, HashSet};
use std::future::{poll_fn, Future};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use tokio::time::Instant;

use crate::memory_context::{self, ContextAnswer, ProjectContext};
use crate::memory_pack_service::entorhinal_packs::EntorhinalPacks;
use crate::memory_profile::project::{self, CatalogRequest};
use crate::memory_profile::{visibility, MemoryContext};

use super::{Inner, Job, Module, Route, Router, RunnerClient, Session, SessionRef};

const ROUND_INTERVAL: Duration = Duration::from_secs(5);
const SETUP_WAIT: Duration = Duration::from_secs(2);
const LOAD_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct Follow {
    read: AtomicU64,
    rounds: Mutex<Rounds>,
    seen: Seen,
    /// A tool call after a restart must check even a stored usable pack:
    /// the record could have changed while the module was down. This set
    /// names the chats already checked in this process, and it outlives a
    /// freed worker so resuming the same chat does not read again.
    read_in_process: Mutex<HashSet<SessionRef>>,
}

#[derive(Default)]
struct Rounds {
    running: bool,
    pending_at: Option<Instant>,
    #[cfg(test)]
    waiting: Vec<tokio::sync::oneshot::Sender<()>>,
}

impl Follow {
    fn read(&self) -> u64 {
        self.read.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// A read can be shared by all live workers of the same project (the
/// project the runner names for the chat). A folder with no project named
/// still follows its workspace on its own route.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Project(String),
    Folder(String),
    /// The runner said the chat belongs to a project, but Entorhinal no
    /// longer lists the chat's folder under that project. Nothing is read
    /// for it until the runner sets the chat up again.
    Detached,
}

#[derive(Clone)]
pub(super) struct Folder {
    path: String,
    scope: Scope,
}

impl Folder {
    #[cfg(test)]
    pub(super) fn path(&self) -> &str {
        &self.path
    }
}

fn folder_of(route: &Route) -> Option<&str> {
    crate::route::memory_folder(route.project.as_ref(), route.workdir.as_deref())
}

pub(super) fn remember_folder<C>(inner: &Inner<C>, route: &Route, setup: bool) {
    let Some(path) = folder_of(route).map(str::to_owned) else {
        return;
    };
    let scope = route.project.as_ref().map_or_else(
        || Scope::Folder(path.clone()),
        |project| {
            if project.id == crate::memory_levels::SUMMARY_ONLY_STAGE_KEY {
                Scope::Detached
            } else {
                Scope::Project(project.id.clone())
            }
        },
    );
    let mut folders = inner.session_folders.lock().expect("session folders");
    let folder = Folder { path, scope };
    if setup {
        folders.insert(route.session.clone(), folder);
    } else {
        folders.entry(route.session.clone()).or_insert(folder);
    }
}

#[derive(Default)]
struct Seen {
    records: Mutex<BTreeMap<Scope, (ProjectContext, MemoryContext)>>,
}

pub(super) fn wake<C: RunnerClient + Router + Send + Sync + 'static>(module: &Module<C>) {
    let inner = &module.inner;
    let mut rounds = inner
        .pack_follow
        .rounds
        .lock()
        .expect("project pack rounds");
    // Keep the first hint in a burst, not every revision and not an
    // ever-receding deadline under a steady stream of registry writes.
    rounds
        .pending_at
        .get_or_insert_with(|| Instant::now() + ROUND_INTERVAL);
    #[cfg(test)]
    if let Some(reads) = inner
        .workspace_reads
        .lock()
        .expect("workspace reads")
        .as_mut()
    {
        let (done, read) = tokio::sync::oneshot::channel();
        reads.push(read);
        rounds.waiting.push(done);
    }
    if rounds.running {
        return;
    }
    rounds.running = true;
    drop(rounds);
    let module = Module {
        inner: inner.clone(),
        stretch_lifetime: None,
    };
    tokio::spawn(async move {
        loop {
            let next = {
                let mut rounds = module
                    .inner
                    .pack_follow
                    .rounds
                    .lock()
                    .expect("project pack rounds");
                let Some(next) = rounds.pending_at else {
                    rounds.running = false;
                    break;
                };
                next
            };
            tokio::time::sleep_until(next).await;
            #[cfg(test)]
            let waiting;
            {
                let mut rounds = module
                    .inner
                    .pack_follow
                    .rounds
                    .lock()
                    .expect("project pack rounds");
                rounds.pending_at = None;
                #[cfg(test)]
                {
                    waiting = std::mem::take(&mut rounds.waiting);
                }
            }
            refresh_live(&module).await;
            #[cfg(test)]
            for done in waiting {
                let _ = done.send(());
            }
        }
    });
}

async fn refresh_live<C: RunnerClient + Router + Send + Sync + 'static>(module: &Module<C>) {
    let inner = &module.inner;
    let scopes = {
        let folders = inner
            .session_folders
            .lock()
            .expect("session folders")
            .clone();
        let workers = inner.workers.lock().expect("worker map");
        let mut scopes = BTreeMap::<Scope, BTreeMap<String, Vec<SessionRef>>>::new();
        for (session, folder) in folders {
            if folder.scope == Scope::Detached || !workers.contains_key(&session) {
                continue;
            }
            scopes
                .entry(folder.scope)
                .or_default()
                .entry(folder.path)
                .or_default()
                .push(session);
        }
        scopes
    };
    inner
        .pack_follow
        .seen
        .records
        .lock()
        .expect("project pack records")
        .retain(|scope, _| scopes.contains_key(scope));
    stream::iter(scopes)
        .for_each_concurrent(8, |(scope, folders)| async move {
            let Some((read, reply, sessions)) = read_scope(module, &scope, folders).await else {
                return;
            };
            let Scope::Project(expected) = &scope else {
                unreachable!("only a project has a pack")
            };
            let cached = inner.pack_follow.seen.cached(&scope, &reply, &inner.packs);
            let outcome = if let Some(cached) = cached {
                cached
            } else {
                let (outcome, load) =
                    project::prepare(ContextAnswer::Answer(reply.clone()), Some(expected));
                let outcome = match load {
                    Some(load) => {
                        load.finish(
                            outcome,
                            &inner.packs,
                            source(inner),
                            Instant::now() + LOAD_DEADLINE,
                        )
                        .await
                    }
                    None => outcome,
                };
                if outcome.profile.state != "unavailable" {
                    inner.pack_follow.seen.keep(scope, reply, &outcome);
                }
                outcome
            };
            let outcome = Arc::new(outcome);
            for key in sessions {
                let _ = module.send(&key, Job::ProjectPack(read, outcome.clone()));
            }
        })
        .await;
    inner.packs.trim();
}

/// A lost or moved checkout must not speak for another checkout of the
/// same project. An unanswered folder stays eligible for the matching
/// answer and for the next round; an explicitly mismatched one does not.
async fn read_scope<C: RunnerClient + Router + Send + Sync + 'static>(
    module: &Module<C>,
    scope: &Scope,
    folders: BTreeMap<String, Vec<SessionRef>>,
) -> Option<(u64, ProjectContext, Vec<SessionRef>)> {
    let inner = &module.inner;
    let mut matched = None;
    let mut sessions = Vec::new();
    for (folder, keys) in folders {
        if matched.is_some() {
            sessions.extend(keys);
            continue;
        }
        let read = inner.pack_follow.read();
        let from = keys.first().expect("a live session");
        let personal = keys.iter().any(|key| module.personal_setup(key));
        match memory_context::read_project(inner.client.as_ref(), from, &folder, personal).await {
            ContextAnswer::Answer(reply) if matches!(scope, Scope::Project(project) if reply.project_id.as_ref() == Some(project)) =>
            {
                matched = Some((read, reply));
                sessions.extend(keys);
            }
            ContextAnswer::Answer(reply) => {
                for key in keys {
                    if matches!(scope, Scope::Project(_)) && !detach(inner, &key, scope, &folder) {
                        continue;
                    }
                    let _ = module.send(
                        &key,
                        Job::Workspace {
                            project: reply.project_id.clone(),
                            workspace: reply.workspace_id.clone(),
                        },
                    );
                }
            }
            _ => sessions.extend(keys),
        }
    }
    matched.map(|(read, reply)| (read, reply, sessions))
}

fn detach<C>(inner: &Inner<C>, key: &SessionRef, scope: &Scope, path: &str) -> bool {
    let mut folders = inner.session_folders.lock().expect("session folders");
    let Some(folder) = folders
        .get_mut(key)
        .filter(|folder| folder.scope == *scope && folder.path == path)
    else {
        return false;
    };
    folder.scope = Scope::Detached;
    true
}

impl Seen {
    fn cached(
        &self,
        scope: &Scope,
        reply: &ProjectContext,
        loader: &crate::memory_profile::Loader,
    ) -> Option<MemoryContext> {
        let records = self.records.lock().expect("project pack records");
        let (old, outcome) = records.get(scope)?;
        if old.project_pack != reply.project_pack
            || old.workspace_id != reply.workspace_id
            || old.domain != reply.domain
        {
            return None;
        }
        let mut outcome = outcome.clone();
        project::attach_loaded(&mut outcome, loader);
        // A catalog chain can have been evicted since the last round. An
        // equal registry record does not make missing bytes usable.
        if outcome.profile.state == "resolved"
            && project::origin(&outcome) == Some("catalog")
            && outcome.loaded.is_none()
        {
            return None;
        }
        Some(outcome)
    }

    fn keep(&self, scope: Scope, reply: ProjectContext, outcome: &MemoryContext) {
        let mut descriptor = outcome.clone();
        descriptor.loaded = None;
        self.records
            .lock()
            .expect("project pack records")
            .insert(scope, (reply, descriptor));
    }
}

fn source<C: RunnerClient + Send + Sync + 'static>(inner: &Inner<C>) -> Arc<EntorhinalPacks<C>> {
    Arc::new(EntorhinalPacks::new(inner.client.clone()))
}

type Loading = tokio::task::JoinHandle<MemoryContext>;

/// An already checked pack needs no wait. Keep a waiter for an in-flight
/// load after Setup lets the chat go, but never beyond the load deadline.
async fn start_load<C: RunnerClient + Send + Sync + 'static>(
    inner: &Inner<C>,
    load: CatalogRequest,
    provisional: &MemoryContext,
) -> Result<MemoryContext, Loading> {
    let fallback = provisional.clone();
    let loader = inner.packs.clone();
    let source = source(inner);
    let deadline = Instant::now() + LOAD_DEADLINE;
    let mut load = Box::pin(async move { load.finish(fallback, &loader, source, deadline).await });
    match poll_fn(|cx| Poll::Ready(load.as_mut().poll(cx))).await {
        Poll::Ready(context) => Ok(context),
        Poll::Pending => Err(tokio::spawn(load)),
    }
}

/// The memory packs a chat worked with when its context was last read. A
/// summary may start before the chat's next Setup, for example one that a
/// restart interrupted, and has to use the texts of the chat's own packs.
pub(super) fn load_saved<C: RunnerClient + Send + Sync + 'static>(
    inner: &Inner<C>,
    agent: Option<&str>,
    session: &mut Session,
) {
    if session.personal() {
        return;
    }
    let saved = inner
        .store
        .as_ref()
        .and_then(|store| store.memory_context(session.key()));
    if let Some(mut context) = saved {
        project::attach_loaded(&mut context, &inner.packs);
        // Legacy rows without an incomplete marker count as answered.
        // Their stored shape does not say which agent the route named.
        session.note_memory_context_agent(agent);
        session.set_memory_context(context);
    }
}

/// Whether the text of the chat's memory pack is here, asking for it if not. A
/// chat that a start brought back by itself has only the pack's name, and the
/// modules that know the rest may start later than this one.
pub(super) async fn bring_text<C: RunnerClient + Send + Sync + 'static>(
    inner: &Inner<C>,
    session: &mut Session,
    worker: &tokio::sync::mpsc::WeakUnboundedSender<Job>,
) -> bool {
    let missing = |session: &Session| {
        session
            .current_memory_context()
            .is_some_and(MemoryContext::lacks_pack)
    };
    if missing(session) {
        let (route, features) = (session.saved_route(), session.features());
        ensure(inner, &route, session, Some(features), worker).await;
    }
    !missing(session)
}

/// A Setup always asks for the folder now. A tool asks only when the
/// outcome was provisional (or has not been read), at most once a minute.
pub(super) async fn ensure<C: RunnerClient + Send + Sync + 'static>(
    inner: &Inner<C>,
    route: &Route,
    session: &mut Session,
    setup: Option<crate::preset::Features>,
    worker: &tokio::sync::mpsc::WeakUnboundedSender<Job>,
) {
    let at_setup = setup.is_some();
    let personal = route.personal();
    if personal && (!session.personal() || session.memory_context_agent().is_some()) {
        session.forget_memory_context();
    }
    let first = session.memory_context_unread();
    if !session.has_memory_context() && !personal {
        load_saved(inner, route.agent_id.as_deref(), session);
    }
    let first_read = first
        && !inner
            .pack_follow
            .read_in_process
            .lock()
            .expect("context reads")
            .contains(&route.session);
    let had_workspace_head = session
        .current_memory_context()
        .is_some_and(|context| context.workspace_head.is_some());
    if !at_setup && had_workspace_head {
        return;
    }
    if (!at_setup && !first_read && !session.memory_context_needs_resolve())
        || !session.begin_memory_context_read(at_setup || first_read)
    {
        return;
    }
    let (folder, stamped) = if at_setup {
        (
            folder_of(route),
            route.project.as_ref().map(|project| project.id.as_str()),
        )
    } else {
        // A tool call uses the project its worker actually writes under, not
        // a different scope on a route that has not set this worker up.
        (session.memory_folder(), session.config_project_id())
    };
    let folder = folder.map(str::to_owned);
    let stamped = stamped.map(str::to_owned);
    let stamped = stamped.as_deref();
    let reserved_project = stamped.filter(|id| crate::memory_levels::is_reserved_project_key(id));
    if let Some(project) = reserved_project.filter(|_| at_setup) {
        session
            .fleet_placement
            .reject_project(&route.session, project);
    }
    // The stored context doesn't hold the workspace a workspace-level agent
    // belongs to, so its first memory call after a restart asks as a Setup
    // would; without the answer the call would be refused.
    let summarizer = setup.map_or_else(|| session.features().summarizer, |it| it.summarizer);
    let route_agent = route.agent_id.as_deref().filter(|_| !personal);
    let fleet_agent = route_agent.filter(|_| stamped.is_none() && summarizer);
    if folder.is_none() && !at_setup && fleet_agent.is_none() {
        return;
    }
    let keep_live_pack =
        at_setup && !first && !had_workspace_head && session.config_project_id() == stamped;
    if first_read {
        inner
            .pack_follow
            .read_in_process
            .lock()
            .expect("context reads")
            .insert(route.session.clone());
    }
    let read = inner.pack_follow.read();
    let lookup_agent = route_agent.filter(|agent| {
        session.memory_context_agent() != Some(*agent)
            || session
                .current_memory_context()
                .is_none_or(|context| context.session_read_incomplete)
    });
    let (mut answer, agent, head) = tokio::join!(
        async {
            match folder.as_deref() {
                Some(folder) => {
                    memory_context::read_project(
                        inner.client.as_ref(),
                        &route.session,
                        folder,
                        personal,
                    )
                    .await
                }
                None => ContextAnswer::NotAnswering,
            }
        },
        memory_context::read_agent(inner.client.as_ref(), &route.session, lookup_agent),
        async {
            if let Some(fleet_agent) = fleet_agent {
                session
                    .fleet_placement
                    .at_setup(inner.client.as_ref(), &route.session, fleet_agent)
                    .await
            } else {
                None
            }
        },
    );
    if head.is_some() || reserved_project.is_some() {
        // A registered project under the working folder does not supply a
        // workspace head's pack, owner, or authority.
        answer = ContextAnswer::NotAnswering;
    } else if folder.is_none() && !had_workspace_head {
        return;
    }
    // A folder may have been reassigned before this route is stamped again.
    // Its new project's pack cannot authorize writes to the former project,
    // and the former project's workspace no longer reaches this folder.
    let reassigned = match &answer {
        ContextAnswer::Answer(project) if stamped.is_some() => {
            (project.project_id.as_deref() != stamped).then(|| project.project_id.clone())
        }
        _ => None,
    };
    if let Some(now) = reassigned {
        session.follow_workspace(now.as_deref(), None);
        answer = ContextAnswer::NotAnswering;
    }
    // Without an answer a chat keeps what it knows. A Setup can put the chat
    // in another project, though, and then the pack and the workspace of the
    // former one are not its own.
    let known = session.current_memory_context().is_some_and(|context| {
        !at_setup
            || context.project_id.is_none()
            || stamped.is_none()
            || context.project_id.as_deref() == stamped
    });
    if !matches!(&answer, ContextAnswer::Answer(_))
        && known
        && head.is_none()
        && !had_workspace_head
        && reserved_project.is_none()
    {
        return;
    }
    let (mut context, load) = project::prepare(answer, stamped);
    if let Some(old) = session.current_memory_context() {
        context.catalog_generations = old.catalog_generations.clone();
        context.ignored_project_pins = old.ignored_project_pins.clone();
        context.agent_gone = old.agent_gone;
        context.session_read_incomplete = old.session_read_incomplete;
    }
    if lookup_agent.is_some() && lookup_agent != session.memory_context_agent() {
        // A different agent's pin or retirement is not an answer for this one.
        context.catalog_generations.clear();
        context.ignored_project_pins.clear();
        context.agent_gone = false;
        context.session_read_incomplete = false;
    }
    memory_context::apply_agent(&mut context, lookup_agent.is_some(), agent);
    if let Some(head) = head.filter(|_| !context.agent_gone) {
        context.profile.state = "resolved".into();
        context.workspace_head = Some(head);
    }
    let apply = |session: &mut Session, outcome| {
        if lookup_agent.is_some() {
            session.note_memory_context_agent(lookup_agent);
        }
        session.apply_project_context(read, outcome, stamped.filter(|_| !personal));
    };
    if let Some(load) = load {
        match start_load(inner, load, &context).await {
            Ok(loaded) => context = loaded,
            Err(mut loading) => {
                if at_setup && first {
                    match tokio::time::timeout(SETUP_WAIT, &mut loading).await {
                        Ok(Ok(outcome)) => {
                            apply(session, outcome);
                            return;
                        }
                        Ok(Err(_)) => {
                            apply(session, context);
                            return;
                        }
                        Err(_) => {}
                    }
                }
                context.loading = true;
                let worker = worker.clone();
                let loader = inner.packs.clone();
                tokio::spawn(async move {
                    if let (Ok(outcome), Some(worker)) = (loading.await, worker.upgrade()) {
                        let _ = worker.send(Job::ProjectPack(read, Arc::new(outcome)));
                    }
                    loader.trim();
                });
                if keep_live_pack {
                    // This Setup supersedes older answers, but the live
                    // chat keeps its authority until this load has an outcome.
                    session.note_project_read(read);
                    return;
                }
            }
        }
    }
    apply(session, context);
}

/// A chat's memory context as its own Setup would have it, for the first
/// view of the chat that a harness switch makes out of it. The stored one
/// lacks two things: the pack's checked contents, and the workspace a
/// workspace-level agent belongs to. `Ok(None)` when the chat has none
/// stored, `Err` when its saved state could not be read.
pub(super) async fn of_stored_chat<C: RunnerClient + Send + Sync + 'static>(
    inner: &Inner<C>,
    chat: &SessionRef,
) -> Result<Option<MemoryContext>, String> {
    let Some(store) = &inner.store else {
        return Ok(None);
    };
    let scope = store.peek_state(chat)?.and_then(|state| state.setup_scope);
    let Some((scope, mut context)) = scope.zip(store.memory_context(chat)) else {
        return Ok(None);
    };
    let Some(own) = scope.project else {
        if let Some(agent) = scope.agent_id.filter(|_| !context.agent_gone) {
            let head = memory_context::FleetPlacement::default()
                .at_setup(inner.client.as_ref(), chat, &agent)
                .await;
            if let Some(head) = head {
                context.profile.state = "resolved".into();
                context.workspace_head = Some(head);
            }
        }
        return Ok(Some(context));
    };
    project::attach_loaded(&mut context, &inner.packs);
    let usable =
        |context: &MemoryContext| visibility::Reader::checked_for_session(Some(context)).is_some();
    if context.profile.state != "resolved" || usable(&context) {
        return Ok(Some(context));
    }
    // No chat has used this pack since the module started: load it now.
    let answer = memory_context::read_project(inner.client.as_ref(), chat, &own.root, false).await;
    let (fresh, load) = project::prepare(answer, Some(&own.id));
    let loaded = match load {
        Some(load) => match start_load(inner, load, &fresh).await {
            Ok(loaded) => Some(loaded),
            Err(loading) => tokio::time::timeout(SETUP_WAIT, loading)
                .await
                .ok()
                .and_then(Result::ok),
        },
        None => Some(fresh),
    };
    match loaded.filter(usable) {
        Some(loaded) => Ok(Some(loaded)),
        None => {
            tracing::warn!(
                session = %chat.session,
                "ck-mc: harness switch: the chat's memory pack could not be loaded; the new chat starts without the memories of the pack's own categories"
            );
            Ok(Some(context))
        }
    }
}

/// Nightly maintenance reads under the module's own identity, without
/// attributing the result to one of the project's chats.
pub(super) enum Nightly {
    Answer(Box<MemoryContext>),
    WrongProject,
    Unanswered,
}

pub(super) async fn nightly<C: RunnerClient + Send + Sync + 'static>(
    inner: &Inner<C>,
    project_id: &str,
    folder: &str,
    personal: bool,
) -> Nightly {
    let identity = SessionRef::new("magic-context", "magic-context", "dreamer-project-pack");
    let answer =
        memory_context::read_project(inner.client.as_ref(), &identity, folder, personal).await;
    match &answer {
        ContextAnswer::Answer(reply) if reply.project_id.as_deref() == Some(project_id) => {}
        ContextAnswer::Answer(_) => return Nightly::WrongProject,
        _ => return Nightly::Unanswered,
    }
    let (mut context, load) = project::prepare(answer, Some(project_id));
    if let Some(load) = load {
        match start_load(inner, load, &context).await {
            Ok(loaded) => context = loaded,
            // The round does not wait on a load; the next round asks again.
            Err(_loading) => context.loading = true,
        }
    }
    Nightly::Answer(Box::new(context))
}
