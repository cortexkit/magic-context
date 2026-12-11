use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::{poll_fn, Future};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use tokio::time::Instant;

use crate::memory_context::{self, ContextAnswer, ProjectContext};
use crate::memory_profile::project::{self, CatalogRequest};
use crate::memory_profile::{EntorhinalPacks, MemoryContext};
use crate::summary::two_pass::{
    pack_authority::Live,
    turn_two::{RecoveryFence, UpkeepAuthority, UpkeepContext},
};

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
    Unseen,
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
    turn_two: Option<(Live, Option<String>)>,
    stamp: u64,
    setup: Option<u64>,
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

pub(super) fn remember_folder<C>(inner: &Inner<C>, route: &Route, setup: bool) -> Option<u64> {
    let mut folders = inner.session_folders.lock().expect("session folders");
    let Some(path) = folder_of(route).map(str::to_owned) else {
        if !setup {
            return None;
        }
        let stamp = inner.pack_follow.read();
        // Without a folder, the chat no longer vouches for the pack used
        // to file memories in its previous project.
        let folder = folders
            .entry(route.session.clone())
            .or_insert_with(|| Folder {
                path: String::new(),
                scope: Scope::Detached,
                turn_two: None,
                stamp,
                setup: Some(stamp),
            });
        folder.turn_two = None;
        if folder.scope == Scope::Unseen {
            folder.scope = Scope::Detached;
        }
        folder.stamp = stamp;
        folder.setup = Some(stamp);
        return Some(stamp);
    };
    let scope = route.project.as_ref().map_or_else(
        || Scope::Folder(path.clone()),
        |project| Scope::Project(project.id.clone()),
    );
    let stamp = inner.pack_follow.read();
    let folder = Folder {
        path,
        scope,
        turn_two: None,
        stamp,
        setup: setup.then_some(stamp),
    };
    if setup
        || folders
            .get(&route.session)
            .is_none_or(|old| old.scope == Scope::Unseen)
    {
        folders.insert(route.session.clone(), folder);
    }
    setup.then_some(stamp)
}

pub(super) fn remember_turn_two<C>(inner: &Inner<C>, session: &Session, setup: Option<u64>) {
    let (Some(project), Some(context), Some(path)) = (
        session.config_project_id(),
        session.current_memory_context(),
        session.memory_folder(),
    ) else {
        return;
    };
    if context
        .project_id
        .as_deref()
        .is_some_and(|id| id != project)
    {
        return;
    }
    let mut folders = inner.session_folders.lock().expect("session folders");
    if let Some(folder) = folders.get_mut(session.key()).filter(|folder| {
        folder.setup == setup
            && folder.path == path
            && matches!(&folder.scope, Scope::Project(id) if id == project)
    }) {
        let (root, _, _) = session.config_inputs();
        let live = session.live_pack_authority();
        if folder
            .turn_two
            .as_ref()
            .is_none_or(|(old, old_root)| !live.same_handle(old) || old_root.as_deref() != root)
        {
            folder.stamp = inner.pack_follow.read();
            folder.turn_two = Some((live, root.map(str::to_owned)));
        }
    }
}

#[derive(Clone)]
pub(crate) struct ProjectStamp {
    folders: Arc<Mutex<HashMap<SessionRef, Folder>>>,
    owner: SessionRef,
    stamp: Option<u64>,
}

impl ProjectStamp {
    pub(crate) fn while_locked<T>(&self, apply: impl FnOnce(&dyn Fn() -> bool) -> T) -> T {
        let folders = self.folders.lock().expect("session folders");
        apply(&|| {
            folders
                .get(&self.owner)
                .is_some_and(|folder| Some(folder.stamp) == self.stamp)
        })
    }
}

pub(super) fn turn_two_recovery<C>(
    inner: &Inner<C>,
    session: &Session,
    project: &str,
    setup: Option<u64>,
    live: &Live,
) -> RecoveryFence {
    let owner = session.key();
    let path = session.memory_folder();
    let workspace_head = session
        .workspace_head()
        .is_some_and(|head| crate::memory_levels::agent_staging_key(&head.agent) == project);
    let folders = inner.session_folders.lock().expect("session folders");
    let stamp = folders
        .get(owner)
        .filter(|folder| {
            folder.setup == setup
                && (workspace_head
                    || (Some(folder.path.as_str()) == path
                        && matches!(&folder.scope, Scope::Project(id) if id == project)))
        })
        .map(|folder| folder.stamp);
    RecoveryFence::new(
        ProjectStamp {
            folders: inner.session_folders.clone(),
            owner: owner.clone(),
            stamp,
        },
        Some(live),
    )
}

pub(super) fn turn_two_upkeep<C>(
    inner: &Inner<C>,
    owner: &SessionRef,
    project: &str,
) -> Option<UpkeepContext> {
    let running = inner.runs.start(owner);
    inner
        .journal
        .gate()
        .check_any_runner(&owner.harness, &owner.session)
        .ok()?;
    let (authority, root, fence) = {
        let mut folders = inner.session_folders.lock().expect("session folders");
        // Give an owner with no folder entry a stamp too. Its first Setup
        // invalidates a write based on the built-in coding pack even if the
        // module later forgets that Setup.
        let folder = folders.entry(owner.clone()).or_insert_with(|| Folder {
            path: String::new(),
            scope: Scope::Unseen,
            turn_two: None,
            stamp: inner.pack_follow.read(),
            setup: None,
        });
        let (authority, root) = match (&folder.scope, &folder.turn_two) {
            (Scope::Unseen, _) => (UpkeepAuthority::CompiledCoding, None),
            (Scope::Project(id), Some((live, root))) if id == project => {
                (UpkeepAuthority::Live(live.clone()), root.clone())
            }
            _ => (UpkeepAuthority::Unavailable, None),
        };
        let live = match &authority {
            UpkeepAuthority::Live(live) => Some(live),
            _ => None,
        };
        let fence = RecoveryFence::new(
            ProjectStamp {
                folders: inner.session_folders.clone(),
                owner: owner.clone(),
                stamp: Some(folder.stamp),
            },
            live,
        );
        (authority, root, fence)
    };
    let settings = inner
        .config
        .resolve_for_project(root.as_deref(), Some(project), "", 0);
    Some(UpkeepContext {
        authority,
        root,
        memory_enabled: settings.memory_enabled,
        auto_promote: settings.auto_promote,
        running,
        fence,
    })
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
            if matches!(folder.scope, Scope::Detached | Scope::Unseen)
                || !workers.contains_key(&session)
            {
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
        match memory_context::read_project(inner.client.as_ref(), from, &folder).await {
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
    folder.stamp = inner.pack_follow.read();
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
    let first = !session.has_memory_context();
    if first {
        if let Some(mut context) = inner
            .store
            .as_ref()
            .and_then(|store| store.memory_context(&route.session))
        {
            project::attach_loaded(&mut context, &inner.packs);
            // Legacy rows without an incomplete marker count as answered.
            // Their stored shape does not say which agent the route named.
            session.note_memory_context_agent(route.agent_id.as_deref());
            session.set_memory_context(context);
        }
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
    let reserved_project = stamped.filter(|id| crate::memory_levels::is_agent_staging_key(id));
    if let Some(project) = reserved_project.filter(|_| at_setup) {
        session
            .fleet_placement
            .reject_project(&route.session, project);
    }
    if folder.is_none() && !at_setup {
        return;
    }
    let keep_live_pack = at_setup && !first && session.config_project_id() == stamped;
    if first_read {
        inner
            .pack_follow
            .read_in_process
            .lock()
            .expect("context reads")
            .insert(route.session.clone());
    }
    let read = inner.pack_follow.read();
    let lookup_agent = route.agent_id.as_deref().filter(|agent| {
        session.memory_context_agent() != Some(*agent)
            || session
                .current_memory_context()
                .is_none_or(|context| context.session_read_incomplete)
    });
    let (mut answer, agent, head) = tokio::join!(
        async {
            match folder.as_deref() {
                Some(folder) => {
                    memory_context::read_project(inner.client.as_ref(), &route.session, folder)
                        .await
                }
                None => ContextAnswer::NotAnswering,
            }
        },
        memory_context::read_agent(inner.client.as_ref(), &route.session, lookup_agent),
        async {
            if at_setup {
                session
                    .fleet_placement
                    .at_setup(
                        inner.client.as_ref(),
                        &route.session,
                        route.agent_id.as_deref(),
                    )
                    .await
            } else {
                None
            }
        },
    );
    let head =
        head.filter(|_| stamped.is_none() && setup.is_some_and(|features| features.summarizer));
    if head.is_some() || reserved_project.is_some() {
        // A registered project under the working folder does not supply a
        // workspace head's pack, owner, or authority.
        answer = ContextAnswer::NotAnswering;
    } else if folder.is_none() && !had_workspace_head {
        return;
    }
    // A folder may have been reassigned before this route is stamped again.
    // Its new project's pack cannot authorize writes to the former project.
    let answer = match &answer {
        ContextAnswer::Answer(project)
            if stamped.is_some() && project.project_id.as_deref() != stamped =>
        {
            ContextAnswer::NotAnswering
        }
        _ => answer,
    };
    if !matches!(&answer, ContextAnswer::Answer(_))
        && session.has_memory_context()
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
        session.apply_project_context(read, outcome);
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
) -> Nightly {
    let identity = SessionRef::new("magic-context", "magic-context", "dreamer-project-pack");
    let answer = memory_context::read_project(inner.client.as_ref(), &identity, folder).await;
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
