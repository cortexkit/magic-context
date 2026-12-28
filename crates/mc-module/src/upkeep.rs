//! Project upkeep: the background work a project needs while its sessions run
//! under ck-mc, as the standalone plugin's maintenance timer does it
//! (`dream-timer.ts`, `runProjectMaintenance`):
//!
//! - a bounded drain of the project's active memories that have no vector for
//!   the configured embedding model, so `ctx_search` and the memory hint find
//!   them by meaning;
//! - the same drain for workspace memories, and for the memories a workspace
//!   head keeps as its own, using the user's model, even when none of the
//!   workspace's projects are active;
//! - when `memory.git_commit_indexing.enabled`, a sweep of new commits on the
//!   project's HEAD into `git_commits` (the `ctx_search` commit source), then
//!   their vectors.
//!
//! Both write `mc.db`. Vectors use the same model ids as the plugin, but the
//! two stores are separate. A git sweep takes a per-project lease and cooldown
//! (`git_sweep_coordinator`), so one process sweeps a project at a time. A
//! memory batch needs no lease: a vector is saved only while the memory still has the text it was
//! computed from, so a duplicate run costs one request and changes nothing.
//!
//! A bounded drain also fills history-chunk vectors using the plugin's canonical
//! raw conversation and windows, only for sessions the module currently owns.
//! The plugin's scheduled model tasks (verifying, curating and classifying
//! memories) remain separate.
//!
//! The database lock is never held across a request or a git run: rows are
//! read, the lock released, the slow work done, and the results written in a
//! fresh transaction that re-checks what it depends on.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::context_db::ContextDb;
use crate::embedding::{encode, DocumentsFailure, Provider};
use crate::git_command::keep_output;

pub(crate) mod cjk_reindex;
pub(crate) mod summary_fts;

/// How often a project's upkeep runs: the plugin's maintenance cadence.
pub const INTERVAL: Duration = Duration::from_secs(15 * 60);
/// How long after start the first run waits, so a restart's Setups and their
/// first reads are not competing with upkeep writes.
pub const BOOT_QUIET: Duration = Duration::from_secs(30);
/// A project with no Setup or notice for this long gets no more upkeep, so a
/// project nobody works in stops costing embedding requests and git runs.
pub const PROJECT_TTL_MS: i64 = 60 * 60_000;

/// Memories handed to the local provider at a time; it splits requests itself.
const MEMORY_PAGE: usize = 64;
/// The HTTP provider sends one request per page, so keep its existing size.
const HTTP_MEMORY_PAGE: usize = 10;
const MEMORY_DRAIN_MAX: usize = 5_000;
const MEMORY_DRAIN_DEADLINE: Duration = Duration::from_secs(60);
/// Commits embedded per request, and the most one sweep embeds
/// (`COMMIT_DRAIN_BATCH_SIZE`, `COMMIT_DRAIN_MAX_PER_SWEEP`).
const COMMIT_BATCH: usize = 16;
/// Commits stored per transaction. Each costs about a millisecond with the
/// commit search index's triggers, and a project's first sweep stores up to
/// its cap (2,000 by default), so one transaction for all of them would
/// hold the shared connection for seconds.
const STORE_BATCH: usize = 200;
const COMMIT_DRAIN_MAX: usize = 500;
/// The longest one sweep spends embedding commits
/// (`GIT_COMMIT_BACKLOG_DRAIN_MAX_MS`).
const COMMIT_DRAIN_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// The shared lease's timing, from `sweep-coordinator.ts`. A successful sweep
/// starts a ten-minute cooldown for every process; a lease is crash recovery
/// and is renewed after each embedding batch, well inside its five minutes.
const SWEEP_COOLDOWN_MS: i64 = 10 * 60_000;
const LEASE_TTL_MS: i64 = 5 * 60_000;
/// A folder that is not a repository, or has no commits yet, is probed again
/// after a day instead of failing the same way every run.
const NON_INDEXABLE_REPROBE_MS: i64 = 24 * 60 * 60_000;

/// `git log`'s time limit and the most output it may produce
/// (`git-log-reader.ts`).
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_MAX_OUTPUT: usize = 32 * 1024 * 1024;
const RECORD_SEPARATOR: char = '\u{1e}';
const FIELD_SEPARATOR: char = '\u{1f}';
const DAY_MS: i64 = 86_400_000;

/// What one project's upkeep does, from its configuration.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// `memory.enabled`: embed the project's memories.
    pub memory: bool,
    /// The configured embedding provider; without one, or while it has no
    /// Synapse lane serving, no vectors are computed and search uses its
    /// word lanes.
    pub embedding: Option<Provider>,
    /// Commit indexing, when `memory.git_commit_indexing.enabled`.
    pub git: Option<GitIndexing>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GitIndexing {
    pub since_days: u64,
    pub max_commits: u64,
}

impl Plan {
    pub fn from_settings(settings: &crate::config::pass_settings::Settings) -> Self {
        Self {
            memory: settings.memory_enabled,
            embedding: settings.embedding.clone(),
            git: settings.git_commits_enabled.then_some(GitIndexing {
                since_days: settings.git_since_days,
                max_commits: settings.git_max_commits,
            }),
        }
    }
}

/// What one run did, for its log line and tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub memories_embedded: usize,
    /// Vector windows saved; a long summary can have many windows.
    pub chunks_embedded: usize,
    /// Summaries whose complete set of windows was saved in the round.
    pub chunk_summaries_embedded: usize,
    /// Absent if the project had no eligible provider or owned sessions.
    pub chunk_stop: Option<ChunkStop>,
    pub sweep: Option<Sweep>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ChunkStop {
    Done,
    Budget,
    Deadline,
    Refusal,
    StoreError,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Sweep {
    /// Another process holds the project's lease.
    LeaseHeld,
    /// A sweep finished less than ten minutes ago, here or elsewhere.
    Cooldown,
    /// The folder has no commits to index; probed again in a day.
    Parked,
    Indexed {
        scanned: usize,
        inserted: usize,
        updated: usize,
        evicted: usize,
        embedded: usize,
    },
    /// Git or the database failed; the lease is released without a cooldown,
    /// so the next run tries again.
    Failed(String),
}

/// One upkeep run for a project. `clock` gives the time in milliseconds; the
/// lease and cooldown are compared against the times other processes write,
/// so production passes the wall clock.
pub async fn run_project(
    db: &ContextDb,
    project: &str,
    root: &Path,
    plan: &Plan,
    clock: &(impl Fn() -> i64 + Sync),
) -> Report {
    run_project_scoped(db, project, root, plan, clock, &Vec::new).await
}

/// `owned` is read again inside every chunk write transaction, so a session
/// moved to another project while the provider ran cannot leave misfiled rows.
pub(crate) async fn run_project_scoped(
    db: &ContextDb,
    project: &str,
    root: &Path,
    plan: &Plan,
    clock: &(impl Fn() -> i64 + Sync),
    owned: &(impl Fn() -> Vec<(String, String)> + Sync),
) -> Report {
    let mut report = Report::default();
    // A Synapse provider learns its lane before any id is read, so the ids
    // this run reads and the vectors it saves come from one lane. With no
    // lane serving, the run embeds nothing and commits are swept without
    // vectors.
    let embedding = match &plan.embedding {
        Some(provider) if provider.prepare().await => Some(provider),
        _ => None,
    };
    if let (true, Some(provider)) = (plan.memory, embedding) {
        report.memories_embedded = embed_memories(db, Some(project), provider).await;
    }
    if let Some(provider) = embedding {
        if let Some(chunks) = chunks::embed(db, project, provider, clock, owned).await {
            report.chunks_embedded = chunks.windows;
            report.chunk_summaries_embedded = chunks.summaries;
            report.chunk_stop = Some(chunks.stop);
        }
    }
    if let Some(git) = plan.git.filter(|_| !missing_root(project, root)) {
        report.sweep = Some(sweep_commits(db, project, root, git, embedding, clock).await);
    }
    report
}

pub(crate) mod chunks;
pub(crate) use chunks::move_chunk_cursor;

fn missing_root(project: &str, root: &Path) -> bool {
    // Removed worktrees can remain active until their last session expires.
    // Only a missing path is quiet: permission and other filesystem errors
    // still reach git's ordinary warning path.
    let missing =
        matches!(root.metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    static MISSING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut projects = MISSING
        .get_or_init(Mutex::default)
        .lock()
        .expect("missing roots");
    if missing {
        if projects.insert(project.to_owned()) {
            tracing::info!(
                %project,
                path = %root.display(),
                "ck-mc: skipping commit sweep because the project root is missing"
            );
        }
    } else {
        // Remember only the current absence: a restored root can be swept
        // normally, and a later removal gets one new notice.
        projects.remove(project);
    }
    missing
}

/// Embed what no project owns: workspace memories, and the memories a
/// workspace head keeps as its own (the agent level). It takes settings
/// without a project overlay, so the user's provider is the only one that
/// receives them, as it is the one a chat without a project searches with.
pub(crate) async fn run_workspace(
    db: &ContextDb,
    user: &crate::config::pass_settings::Settings,
) -> usize {
    let Some(provider) = user.embedding.as_ref().filter(|_| user.memory_enabled) else {
        return 0;
    };
    if !provider.prepare().await {
        return 0;
    }
    embed_memories(db, None, provider).await
}

/// Embed missing vectors for this model: either one project's memories or
/// the workspace and agent ones, never both in one request.
async fn embed_memories(db: &ContextDb, project: Option<&str>, provider: &Provider) -> usize {
    let page_size = match provider {
        Provider::Http(_) => HTTP_MEMORY_PAGE,
        Provider::Synapse(_) => MEMORY_PAGE,
    };
    drain_memories(
        db,
        project,
        &Asked::of(provider),
        page_size,
        Moment::now,
        |texts| async move { provider.try_embed_documents(&texts).await },
    )
    .await
}

type Vectors = Vec<Option<Vec<f32>>>;

/// The model a round asks for vectors.
struct Asked {
    /// The id its vectors are stored under.
    model_id: String,
    /// That id with the length texts are cut to before they are sent. What an
    /// endpoint refused is remembered under this name. With another
    /// `max_input_tokens` the same texts may pass, so they are then sent in the
    /// next round.
    sent_as: String,
}

impl Asked {
    fn of(provider: &Provider) -> Self {
        Self::new(provider.model_id(), provider.chunk_max_input_tokens())
    }

    fn new(model_id: String, max_input_tokens: u64) -> Self {
        Self {
            sent_as: format!("{model_id} {max_input_tokens}"),
            model_id,
        }
    }
}

/// One point in time on two clocks. A round's own time limit runs on the
/// first, which stands still while the computer sleeps. The pauses of hours
/// after a refusal run on the wall clock: on the first, a laptop open for two
/// hours a day would stretch twelve hours to six days.
#[derive(Clone, Copy)]
struct Moment {
    running: Instant,
    wall_ms: i64,
}

impl Moment {
    fn now() -> Self {
        Self {
            running: Instant::now(),
            wall_ms: crate::memory_writes::now_ms(),
        }
    }
}

/// What one page of texts came to.
struct Page {
    /// A vector, or none, for each text, in order.
    vectors: Vectors,
    /// Why the round ends with this page.
    stop: Option<Stop>,
}

/// How a page ends its round, by where the next round starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// A failure every other text would meet too. The next round starts where
    /// this one did.
    Failed,
    /// The endpoint refused the page, and this round already sent another one
    /// text by text. The next round starts with this page.
    AtPage,
    /// The endpoint refused the page and there is nothing more to learn from
    /// it now. The next round starts behind it.
    BehindPage,
}

/// How long a model whose endpoint refused a page and then every text of it
/// is asked nothing text by text. Such an endpoint most likely refuses
/// everything, for example because the model name is wrong, and sending each
/// round's first page text by text would cost dozens of requests every
/// quarter of an hour that can't succeed.
const SPLIT_PAUSE: Duration = Duration::from_secs(6 * 60 * 60);
/// How long the texts of such a page are left out of requests. They would
/// have any page they share with a new text refused, and while the pause
/// lasts that new text would get no vector. It is longer than the pause, so
/// that when the pause ends other texts are tried before these: otherwise the
/// same few refused texts could start the next pause each time, and the texts
/// of another project would never be sent one at a time.
const REFUSED_TEXT_PAUSE: Duration = Duration::from_secs(12 * 60 * 60);

/// Whether a pause of length `pause` that began at `since_ms` still lasts. It
/// is over when the clock was set back to before it began.
fn lasts(pause: Duration, since_ms: i64, now_ms: i64) -> bool {
    (0..pause.as_millis() as i64).contains(&(now_ms - since_ms))
}

/// What is remembered of a model whose endpoint refused every text of a page,
/// with wall-clock times in milliseconds.
struct Refusals {
    page_at: i64,
    text_at: HashMap<String, i64>,
}

/// [`Refusals`] by store and [`Asked::sent_as`]. They live only in memory: a
/// restart asks again at once.
static REFUSALS: LazyLock<Mutex<HashMap<(PathBuf, String), Refusals>>> =
    LazyLock::new(Mutex::default);

/// What one round may still send text by text.
struct Splits {
    key: (PathBuf, String),
    /// The model is in its [`SPLIT_PAUSE`].
    paused: bool,
    /// The round already sent a page text by text.
    used: bool,
}

impl Splits {
    fn new(db: &ContextDb, asked: &Asked, now_ms: i64) -> Self {
        let key = (db.path.clone(), asked.sent_as.clone());
        let paused = REFUSALS
            .lock()
            .expect("embedding refusals")
            .get(&key)
            .is_some_and(|refusals| lasts(SPLIT_PAUSE, refusals.page_at, now_ms));
        Self {
            key,
            paused,
            used: false,
        }
    }

    /// Whether each of `texts` is worth sending now ([`REFUSED_TEXT_PAUSE`]).
    fn worth_sending(&self, texts: &[String], now_ms: i64) -> Vec<bool> {
        let refusals = REFUSALS.lock().expect("embedding refusals");
        let refusals = refusals.get(&self.key);
        texts
            .iter()
            .map(|text| {
                refusals
                    .and_then(|refusals| refusals.text_at.get(text))
                    .is_none_or(|at| !lasts(REFUSED_TEXT_PAUSE, *at, now_ms))
            })
            .collect()
    }

    /// The endpoint refused a page, and then each of its `texts` alone.
    fn all_refused(&self, texts: Vec<String>, now_ms: i64) {
        let mut refusals = REFUSALS.lock().expect("embedding refusals");
        let refusals = refusals
            .entry(self.key.clone())
            .or_insert_with(|| Refusals {
                page_at: now_ms,
                text_at: HashMap::new(),
            });
        refusals.page_at = now_ms;
        refusals
            .text_at
            .retain(|_, at| lasts(REFUSED_TEXT_PAUSE, *at, now_ms));
        refusals
            .text_at
            .extend(texts.into_iter().map(|text| (text, now_ms)));
    }
}

/// Embed a page: the texts worth sending ([`Splits::worth_sending`]) as
/// [`send_page`] does, and no vector for the others.
async fn embed_page<F>(
    texts: Vec<String>,
    splits: &mut Splits,
    now_ms: i64,
    go_on: impl Fn() -> bool,
    embed: &impl Fn(Vec<String>) -> F,
) -> Page
where
    F: Future<Output = Result<Vectors, DocumentsFailure>>,
{
    let sent = splits.worth_sending(&texts, now_ms);
    let texts: Vec<String> = texts
        .into_iter()
        .zip(&sent)
        .filter_map(|(text, sent)| sent.then_some(text))
        .collect();
    if texts.is_empty() {
        return Page {
            vectors: vec![None; sent.len()],
            stop: None,
        };
    }
    let page = send_page(texts, splits, now_ms, go_on, embed).await;
    let mut vectors = page.vectors.into_iter();
    Page {
        vectors: sent
            .into_iter()
            .map(|sent| if sent { vectors.next().flatten() } else { None })
            .collect(),
        stop: page.stop,
    }
}

/// Embed `texts` in one request. When the endpoint refuses the request for
/// its content, the texts go again one at a time, so a text it won't take
/// (one over its input limit) keeps only itself from getting a vector. That
/// costs a request per text, so a round does it for one page, and another
/// refused page ends the round. When not one of the texts gets a vector the
/// round ends too, and no page of the model is split again for
/// [`SPLIT_PAUSE`]. `go_on` is asked before each of those requests, and a page
/// it cuts short has fewer vectors than texts.
async fn send_page<F>(
    texts: Vec<String>,
    splits: &mut Splits,
    now_ms: i64,
    go_on: impl Fn() -> bool,
    embed: &impl Fn(Vec<String>) -> F,
) -> Page
where
    F: Future<Output = Result<Vectors, DocumentsFailure>>,
{
    let stopped = |vectors, stop| Page {
        vectors,
        stop: Some(stop),
    };
    match embed(texts.clone()).await {
        Ok(vectors) => {
            return Page {
                vectors,
                stop: None,
            }
        }
        Err(DocumentsFailure::Failed) => return stopped(Vec::new(), Stop::Failed),
        Err(DocumentsFailure::Refused) if splits.paused => {
            return stopped(Vec::new(), Stop::BehindPage)
        }
        // The one text was just sent alone.
        Err(DocumentsFailure::Refused) if texts.len() == 1 => {
            return Page {
                vectors: vec![None],
                stop: None,
            }
        }
        Err(DocumentsFailure::Refused) if splits.used => return stopped(Vec::new(), Stop::AtPage),
        Err(DocumentsFailure::Refused) => splits.used = true,
    }
    let mut vectors = Vec::with_capacity(texts.len());
    for text in &texts {
        if !go_on() {
            return Page {
                vectors,
                stop: None,
            };
        }
        match embed(vec![text.clone()]).await {
            Ok(answer) => vectors.push(answer.into_iter().next().flatten()),
            Err(DocumentsFailure::Refused) => vectors.push(None),
            Err(DocumentsFailure::Failed) => return stopped(vectors, Stop::Failed),
        }
    }
    if vectors.iter().all(Option::is_none) {
        splits.all_refused(texts, now_ms);
        return stopped(vectors, Stop::BehindPage);
    }
    Page {
        vectors,
        stop: None,
    }
}

/// What a round leaves for the next one, by store, scope and model (for
/// memories and commits, [`Asked::sent_as`]). It lives only in memory.
struct Resume<T>(Mutex<HashMap<(PathBuf, String, String), T>>);

// Where a refused page stopped a round ([`Stop`]). The next round starts
// there, and one that reaches the end starts at the front again, so texts the
// endpoint keeps refusing at the front never hold back what is behind them.
// After a restart a round starts at the front.
static MEMORY_RESUME: LazyLock<Resume<i64>> = LazyLock::new(Resume::default);
static COMMIT_RESUME: LazyLock<Resume<(i64, String)>> = LazyLock::new(Resume::default);

impl<T> Default for Resume<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T: Clone> Resume<T> {
    fn get(&self, db: &ContextDb, scope: &str, model_id: &str) -> Option<T> {
        let key = (db.path.clone(), scope.to_owned(), model_id.to_owned());
        self.0.lock().expect("resume positions").get(&key).cloned()
    }

    fn set(&self, db: &ContextDb, scope: &str, model_id: &str, position: Option<T>) {
        let key = (db.path.clone(), scope.to_owned(), model_id.to_owned());
        let mut positions = self.0.lock().expect("resume positions");
        match position {
            Some(position) => positions.insert(key, position),
            None => positions.remove(&key),
        };
    }
}

const MISSING_MEMORIES: &str = "FROM memories m
    LEFT JOIN memory_embeddings me ON m.id = me.memory_id AND me.model_id = ?1
    WHERE ((m.level = 'project' AND m.owner_id = ?2)
           OR (?2 IS NULL AND m.level IN ('workspace', 'agent')))
        AND m.status IN ('active', 'permanent') AND me.memory_id IS NULL";

type MemoryRow = (i64, String, String);

async fn drain_memories<F>(
    db: &ContextDb,
    project: Option<&str>,
    asked: &Asked,
    page_size: usize,
    now: impl Fn() -> Moment,
    embed: impl Fn(Vec<String>) -> F,
) -> usize
where
    F: Future<Output = Result<Vectors, DocumentsFailure>>,
{
    let model_id = asked.model_id.as_str();
    let started = now();
    let deadline = started.running + MEMORY_DRAIN_DEADLINE;
    let mut splits = Splits::new(db, asked, started.wall_ms);
    let scope = project.unwrap_or("workspace and agent memories");
    let select = format!(
        "SELECT m.id, m.content, m.normalized_hash {MISSING_MEMORIES}
         AND m.id > ?3 ORDER BY m.id LIMIT ?4"
    );
    let mut last_id = MEMORY_RESUME.get(db, scope, &asked.sent_as).unwrap_or(0);
    let (mut attempted, mut saved) = (0, 0);
    // Let an in-flight page finish. Charge the row budget for every attempt,
    // not just vectors that were returned and are still valid at save time.
    while attempted < MEMORY_DRAIN_MAX && now().running < deadline {
        let limit = page_size.min(MEMORY_DRAIN_MAX - attempted) as i64;
        let read = db.with_connection(|conn| -> rusqlite::Result<Vec<MemoryRow>> {
            let mut statement = conn.prepare_cached(&select)?;
            let rows = statement.query_map(params![model_id, project, last_id, limit], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            rows.collect()
        });
        let rows = match read {
            Ok(rows) if !rows.is_empty() => rows,
            // Nothing is left behind the page an earlier round stopped at.
            Ok(_) if attempted == 0 && last_id != 0 => {
                last_id = 0;
                continue;
            }
            Ok(_) => {
                MEMORY_RESUME.set(db, scope, &asked.sent_as, None);
                return saved;
            }
            Err(error) => {
                tracing::warn!(%scope, %error, "ck-mc: upkeep could not read memories");
                return saved;
            }
        };
        // Even a row with no usable vector must not block later ids. The
        // cursor is local so the next round can try the skipped row again.
        let before = last_id;
        last_id = rows.last().expect("nonempty memory page").0;
        attempted += rows.len();
        let texts = rows.iter().map(|(_, text, _)| text.clone()).collect();
        let page = embed_page(
            texts,
            &mut splits,
            now().wall_ms,
            || now().running < deadline,
            &embed,
        )
        .await;
        match db.with_connection(|conn| {
            save_memory_vectors(conn, project, model_id, &rows, page.vectors)
        }) {
            Ok(count) => saved += count,
            Err(error) => {
                tracing::warn!(%scope, %error, "ck-mc: upkeep could not save memory vectors");
                return saved;
            }
        }
        if let Some(stop) = page.stop {
            match stop {
                Stop::Failed => {}
                Stop::AtPage => MEMORY_RESUME.set(db, scope, &asked.sent_as, Some(before)),
                Stop::BehindPage => MEMORY_RESUME.set(db, scope, &asked.sent_as, Some(last_id)),
            }
            return saved;
        }
    }
    let remaining = db.with_connection(|conn| {
        conn.query_row(
            &format!("SELECT COUNT(*) {MISSING_MEMORIES}"),
            params![model_id, project],
            |row| row.get::<_, i64>(0),
        )
    });
    if let Ok(remaining @ 1..) = remaining {
        tracing::info!(%scope, embedded_count = %saved, remaining_count = %remaining,
            "ck-mc: memory embedding drain reached its round budget");
    }
    saved
}

pub(crate) fn save_memory_vectors(
    conn: &mut Connection,
    project: Option<&str>,
    model_id: &str,
    rows: &[MemoryRow],
    vectors: Vec<Option<Vec<f32>>>,
) -> rusqlite::Result<usize> {
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut saved = 0;
    {
        // The plugin's hash-guarded save: a memory edited while its vector
        // was computed keeps no vector, and gets one on a later run.
        let mut statement = transaction.prepare(
            "INSERT INTO memory_embeddings (memory_id, embedding, model_id) \
             SELECT ?1, ?2, ?3 FROM memories WHERE id = ?1 AND normalized_hash = ?4
               AND ((level = 'project' AND owner_id = ?5)
                 OR (?5 IS NULL AND level IN ('workspace', 'agent') AND status IN ('active', 'permanent'))) \
             ON CONFLICT(memory_id, model_id) DO UPDATE SET embedding = excluded.embedding",
        )?;
        for ((id, _, hash), vector) in rows.iter().zip(vectors) {
            if let Some(vector) = vector {
                saved +=
                    statement.execute(params![id, encode(&vector), model_id, hash, project])?;
            }
        }
    }
    transaction.commit()?;
    Ok(saved)
}

/// Index the project's new commits and embed what has no vector yet, under
/// the shared lease (`sweepGitCommits`).
async fn sweep_commits(
    db: &ContextDb,
    project: &str,
    root: &Path,
    git: GitIndexing,
    embedding: Option<&Provider>,
    clock: &(impl Fn() -> i64 + Sync),
) -> Sweep {
    let holder = format!(
        "ck-mc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    );
    match db.with_connection(|conn| acquire_lease(conn, project, &holder, clock())) {
        Ok(Lease::Acquired) => {}
        Ok(Lease::Held) => return Sweep::LeaseHeld,
        Ok(Lease::Cooldown) => return Sweep::Cooldown,
        Err(error) => return Sweep::Failed(error.to_string()),
    }
    // A project known only by its folder path has no repository identity.
    if project.starts_with("dir:") {
        return park(db, project, &holder, clock);
    }
    let latest = db.with_connection(|conn| {
        conn.query_row(
            "SELECT sha FROM git_commits WHERE project_path = ?1 \
             ORDER BY committed_at DESC, sha DESC LIMIT 1",
            params![project],
            |row| row.get::<_, String>(0),
        )
        .optional()
    });
    let latest = match latest {
        Ok(latest) => latest,
        Err(error) => return fail(db, project, &holder, error.to_string()),
    };
    let since_ms = clock() - git.since_days as i64 * DAY_MS;
    let root_owned = root.to_owned();
    let max = git.max_commits;
    let read = tokio::task::spawn_blocking(move || {
        read_commits(&root_owned, since_ms, max, latest.as_deref())
    })
    .await
    .unwrap_or_else(|error| Err(GitFailure::Transient(error.to_string())));
    let commits = match read {
        Ok(commits) => commits,
        Err(GitFailure::NotARepo | GitFailure::NoHead) => return park(db, project, &holder, clock),
        Err(GitFailure::Transient(message)) => return fail(db, project, &holder, message),
    };
    let scanned = commits.len();
    let stored = store_in_batches(db, project, &holder, &commits, max, clock);
    let (inserted, updated, evicted) = match stored {
        Ok(Some(counts)) => counts,
        Ok(None) => {
            return fail(
                db,
                project,
                &holder,
                "the sweep's lease lapsed while its commits were stored".into(),
            )
        }
        Err(error) => return fail(db, project, &holder, error.to_string()),
    };
    let embedded = match embedding {
        Some(provider) => embed_commits(db, project, &holder, provider, clock).await,
        None => 0,
    };
    let marked = db.with_connection(|conn| mark_swept(conn, project, &holder, clock()));
    if !matches!(marked, Ok(true)) {
        // The lease lapsed while this sweep ran: the work stays, but the
        // cooldown is not advanced for a sweep another process may now run.
        let _ = db.with_connection(|conn| release_lease(conn, project, &holder));
    }
    Sweep::Indexed {
        scanned,
        inserted,
        updated,
        evicted,
        embedded,
    }
}

fn park(db: &ContextDb, project: &str, holder: &str, clock: &(impl Fn() -> i64 + Sync)) -> Sweep {
    let parked = db.with_connection(|conn| park_lease(conn, project, holder, clock()));
    if !matches!(parked, Ok(true)) {
        let _ = db.with_connection(|conn| release_lease(conn, project, holder));
    }
    Sweep::Parked
}

fn fail(db: &ContextDb, project: &str, holder: &str, message: String) -> Sweep {
    let _ = db.with_connection(|conn| release_lease(conn, project, holder));
    tracing::warn!(%project, error = %message, "ck-mc: commit sweep failed");
    Sweep::Failed(message)
}

/// Embed the project's commits that have no vector, newest first, in batches,
/// renewing the lease after each. Stops at the cap, the deadline, a lost
/// lease, a failed request, a refused batch that ends the round
/// ([`send_page`]) or a short batch.
async fn embed_commits(
    db: &ContextDb,
    project: &str,
    holder: &str,
    provider: &Provider,
    clock: &(impl Fn() -> i64 + Sync),
) -> usize {
    let asked = Asked::of(provider);
    let model_id = asked.model_id.as_str();
    let started = Moment::now();
    let deadline = started.running + COMMIT_DRAIN_DEADLINE;
    let mut splits = Splits::new(db, &asked, started.wall_ms);
    let embed = |texts: Vec<String>| async move { provider.try_embed_documents(&texts).await };
    let holds_lease = || {
        let renewed = db.with_connection(|conn| renew_lease(conn, project, holder, clock()));
        matches!(renewed, Ok(true))
    };
    // The last commit of the batch before, so a commit that got no vector
    // isn't read again in this round.
    let mut after = COMMIT_RESUME.get(db, project, &asked.sent_as);
    let (mut total, mut read_any) = (0, false);
    while total < COMMIT_DRAIN_MAX && Instant::now() < deadline {
        let rows = db.with_connection(|conn| -> rusqlite::Result<Vec<(String, String, i64)>> {
            let (time, sha) = after.clone().unzip();
            let mut statement = conn.prepare(
                "SELECT c.sha, c.message, c.committed_at FROM git_commits c \
                 LEFT JOIN git_commit_embeddings e \
                     ON e.project_path = c.project_path AND e.sha = c.sha AND e.model_id = ?1 \
                 WHERE c.project_path = ?2 AND e.sha IS NULL \
                     AND (?4 IS NULL OR (c.committed_at, c.sha) < (?4, ?5)) \
                 ORDER BY c.committed_at DESC, c.sha DESC LIMIT ?3",
            )?;
            let rows = statement
                .query_map(
                    params![model_id, project, COMMIT_BATCH as i64, time, sha],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?
                .collect();
            rows
        });
        let Ok(rows) = rows else { break };
        let Some((sha, _, time)) = rows.last() else {
            // Nothing is left behind the batch an earlier sweep stopped at.
            if !read_any && after.take().is_some() {
                continue;
            }
            COMMIT_RESUME.set(db, project, &asked.sent_as, None);
            break;
        };
        read_any = true;
        let before = after.replace((*time, sha.clone()));
        let texts = rows.iter().map(|(_, message, _)| message.clone()).collect();
        let page = embed_page(
            texts,
            &mut splits,
            Moment::now().wall_ms,
            || Instant::now() < deadline && holds_lease(),
            &embed,
        )
        .await;
        let now = clock();
        let saved = db.with_connection(|conn| -> rusqlite::Result<usize> {
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut saved = 0;
            {
                let mut statement = transaction.prepare(
                    "INSERT INTO git_commit_embeddings (project_path, sha, embedding, model_id, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(project_path, sha, model_id) DO UPDATE SET \
                     embedding = excluded.embedding, created_at = excluded.created_at",
                )?;
                for ((sha, ..), vector) in rows.iter().zip(page.vectors) {
                    if let Some(vector) = vector {
                        saved += statement.execute(params![
                            project,
                            sha,
                            encode(&vector),
                            model_id,
                            now
                        ])?;
                    }
                }
            }
            transaction.commit()?;
            Ok(saved)
        });
        let Ok(saved) = saved else { break };
        total += saved;
        if let Some(stop) = page.stop {
            match stop {
                Stop::Failed => {}
                Stop::AtPage => COMMIT_RESUME.set(db, project, &asked.sent_as, before),
                Stop::BehindPage => COMMIT_RESUME.set(db, project, &asked.sent_as, after),
            }
            break;
        }
        if !holds_lease() {
            break;
        }
        if rows.len() < COMMIT_BATCH {
            COMMIT_RESUME.set(db, project, &asked.sent_as, None);
            break;
        }
    }
    total
}

/// Store `commits` (newest first, as `git log` lists them) a batch per
/// transaction, oldest batch first, renewing the lease before each batch
/// after the first. Between batches the shared connection is free for other
/// calls. The order matters for a sweep that stops part way: the next sweep
/// reads only the history after the newest commit stored, and with the
/// oldest batches stored first that history holds every commit not yet
/// stored. Returns the summed counts, or `None` when the lease lapsed.
fn store_in_batches(
    db: &ContextDb,
    project: &str,
    holder: &str,
    commits: &[Commit],
    max: u64,
    clock: &(impl Fn() -> i64 + Sync),
) -> rusqlite::Result<Option<(usize, usize, usize)>> {
    let (mut inserted, mut updated, mut evicted) = (0, 0, 0);
    // A sweep with nothing new still stores once, so a lowered cap evicts.
    let batches: Vec<&[Commit]> = if commits.is_empty() {
        vec![&[]]
    } else {
        commits.rchunks(STORE_BATCH).collect()
    };
    for (index, batch) in batches.into_iter().enumerate() {
        if index > 0 && !db.with_connection(|conn| renew_lease(conn, project, holder, clock()))? {
            return Ok(None);
        }
        let counts =
            db.with_connection(|conn| store_commits(conn, project, batch, max, clock()))?;
        inserted += counts.0;
        updated += counts.1;
        evicted += counts.2;
    }
    Ok(Some((inserted, updated, evicted)))
}

/// Upsert `commits` and evict the oldest past `max`, in one transaction.
/// Returns how many were inserted, updated (message changed) and evicted.
fn store_commits(
    conn: &mut Connection,
    project: &str,
    commits: &[Commit],
    max: u64,
    now: i64,
) -> rusqlite::Result<(usize, usize, usize)> {
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (mut inserted, mut updated) = (0, 0);
    {
        // Asked for each commit just before it is written, so the answer also
        // covers one listed twice, and a sweep costs what it stores rather
        // than what the project already holds.
        let mut known = transaction
            .prepare("SELECT 1 FROM git_commits WHERE project_path = ?1 AND sha = ?2")?;
        // The plugin's upsert, per project: an unchanged message is skipped
        // by the WHERE clause, so only real changes count and fire the search
        // index's triggers. A commit another project already indexed gets a
        // row of this project's own.
        let mut statement = transaction.prepare(
            "INSERT INTO git_commits (sha, project_path, short_sha, message, author, committed_at, indexed_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(project_path, sha) DO UPDATE SET \
                 short_sha = excluded.short_sha, \
                 message = excluded.message, author = excluded.author, \
                 committed_at = excluded.committed_at, indexed_at = excluded.indexed_at \
             WHERE git_commits.message != excluded.message",
        )?;
        for commit in commits {
            let exists = known.exists(params![project, commit.sha])?;
            let changes = statement.execute(params![
                commit.sha,
                project,
                &commit.sha[..7],
                commit.message,
                commit.author,
                commit.committed_at_ms,
                now
            ])?;
            if changes > 0 {
                if exists {
                    updated += 1;
                } else {
                    inserted += 1;
                }
            }
        }
    }
    let count = |transaction: &rusqlite::Transaction| -> rusqlite::Result<usize> {
        transaction.query_row(
            "SELECT COUNT(*) FROM git_commits WHERE project_path = ?1",
            params![project],
            |row| row.get::<_, i64>(0).map(|count| count as usize),
        )
    };
    let before = count(&transaction)?;
    let mut evicted = 0;
    if before as u64 > max {
        transaction.execute(
            "DELETE FROM git_commits WHERE rowid IN (\
                 SELECT rowid FROM git_commits WHERE project_path = ?1 \
                 ORDER BY committed_at DESC, sha DESC LIMIT -1 OFFSET ?2)",
            params![project, max as i64],
        )?;
        evicted = before - count(&transaction)?;
    }
    transaction.commit()?;
    Ok((inserted, updated, evicted))
}

enum Lease {
    Acquired,
    Held,
    Cooldown,
}

/// `acquireGitSweepLease`: refused while another holder's lease is live or a
/// sweep finished less than the cooldown ago.
fn acquire_lease(
    conn: &mut Connection,
    project: &str,
    holder: &str,
    now: i64,
) -> rusqlite::Result<Lease> {
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row: Option<(Option<String>, Option<i64>, Option<i64>)> = transaction
        .query_row(
            "SELECT lease_holder, lease_expires_at, last_swept_at \
             FROM git_sweep_coordinator WHERE project_path = ?1",
            params![project],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((holder_now, expires, swept)) = row {
        if holder_now.is_some() && expires.is_some_and(|expires| expires > now) {
            return Ok(Lease::Held);
        }
        if swept.is_some_and(|swept| swept + SWEEP_COOLDOWN_MS > now) {
            return Ok(Lease::Cooldown);
        }
    }
    transaction.execute(
        "INSERT INTO git_sweep_coordinator (project_path, lease_holder, lease_expires_at, last_swept_at) \
         VALUES (?1, ?2, ?3, NULL) \
         ON CONFLICT(project_path) DO UPDATE SET \
             lease_holder = excluded.lease_holder, lease_expires_at = excluded.lease_expires_at",
        params![project, holder, now + LEASE_TTL_MS],
    )?;
    transaction.commit()?;
    Ok(Lease::Acquired)
}

/// Extend this holder's live lease; `false` when it lapsed or was taken.
fn renew_lease(
    conn: &mut Connection,
    project: &str,
    holder: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    owned_update(
        conn,
        "UPDATE git_sweep_coordinator SET lease_expires_at = ?1 \
         WHERE project_path = ?2 AND lease_holder = ?3 AND lease_expires_at > ?4",
        params![now + LEASE_TTL_MS, project, holder, now],
    )
}

/// Release this holder's live lease and start the cooldown.
fn mark_swept(
    conn: &mut Connection,
    project: &str,
    holder: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    owned_update(
        conn,
        "UPDATE git_sweep_coordinator SET lease_holder = NULL, lease_expires_at = NULL, last_swept_at = ?1 \
         WHERE project_path = ?2 AND lease_holder = ?3 AND lease_expires_at > ?4",
        params![now, project, holder, now],
    )
}

/// Release this holder's live lease with a cooldown that ends a day from now
/// (`parkGitSweepNonIndexable`: the sweep time is future-dated so the usual
/// cooldown arithmetic gives the long re-probe).
fn park_lease(
    conn: &mut Connection,
    project: &str,
    holder: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    owned_update(
        conn,
        "UPDATE git_sweep_coordinator SET lease_holder = NULL, lease_expires_at = NULL, last_swept_at = ?1 \
         WHERE project_path = ?2 AND lease_holder = ?3 AND lease_expires_at > ?4",
        params![now + NON_INDEXABLE_REPROBE_MS - SWEEP_COOLDOWN_MS, project, holder, now],
    )
}

/// Release this holder's lease without touching the cooldown.
fn release_lease(conn: &mut Connection, project: &str, holder: &str) -> rusqlite::Result<bool> {
    owned_update(
        conn,
        "UPDATE git_sweep_coordinator SET lease_holder = NULL, lease_expires_at = NULL \
         WHERE project_path = ?1 AND lease_holder = ?2",
        params![project, holder],
    )
}

fn owned_update(
    conn: &mut Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<bool> {
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = transaction.execute(sql, params)? == 1;
    transaction.commit()?;
    Ok(changed)
}

/// One commit as `git log` printed it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Commit {
    sha: String,
    /// Subject, then a blank line and the body when there is one.
    message: String,
    author: Option<String>,
    committed_at_ms: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum GitFailure {
    NotARepo,
    NoHead,
    /// Git is missing, timed out or failed some other way: tried again on the
    /// next run.
    Transient(String),
}

/// `git log` on HEAD without merges, newest first, at most `max` commits, no
/// older than `since_ms`, and without history reachable from `exclude` (the
/// newest commit already indexed). A date cutoff alone would miss a merged
/// branch's commits dated before the last sweep. An excluded commit that no
/// longer exists bounds nothing, so the read is repeated without it.
fn read_commits(
    root: &Path,
    since_ms: i64,
    max: u64,
    exclude: Option<&str>,
) -> Result<Vec<Commit>, GitFailure> {
    let exclude = exclude.filter(|sha| is_object_name(sha));
    let mut args = vec!["log".to_owned(), "HEAD".to_owned()];
    if let Some(sha) = exclude {
        args.push(format!("^{sha}"));
    }
    args.extend([
        "--no-merges".to_owned(),
        format!("--max-count={max}"),
        format!("--format=%H{FIELD_SEPARATOR}%s{FIELD_SEPARATOR}%ae{FIELD_SEPARATOR}%ct{FIELD_SEPARATOR}%b{RECORD_SEPARATOR}"),
    ]);
    if since_ms > 0 {
        args.push(format!("--since={}", iso_8601(since_ms)));
    }
    // With nothing after it, `--` makes every argument above a revision, so a
    // worktree file named like one cannot make git's reading ambiguous.
    args.push("--".to_owned());
    match run_git(root, &args) {
        Ok(stdout) => Ok(parse_log(&stdout)),
        Err(message) if exclude.is_some() && message.contains("bad object") => {
            read_commits(root, since_ms, max, None)
        }
        Err(message) => Err(classify(message)),
    }
}

/// `classifyGitLogFailure`.
fn classify(message: String) -> GitFailure {
    if message.contains("not a git repository") {
        GitFailure::NotARepo
    } else if message.contains("unknown revision or path not in the working tree")
        || message.contains("does not have any commits yet")
        || message.contains("bad revision")
    {
        GitFailure::NoHead
    } else {
        GitFailure::Transient(message.chars().take(500).collect())
    }
}

/// The git process [`run_git`] starts. Its messages are in English whatever
/// language the computer uses, because [`classify`] reads them.
fn git_command(root: &Path, args: &[String]) -> Command {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(root)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        // No console window flashes on Windows (CREATE_NO_WINDOW).
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}

/// Run git in `root` and return its standard output, or its error text. Git
/// is killed past [`GIT_TIMEOUT`]; output past [`GIT_MAX_OUTPUT`] is a
/// failure, as the plugin's buffer limit makes it.
fn run_git(root: &Path, args: &[String]) -> Result<String, String> {
    let mut child = git_command(root, args)
        .spawn()
        .map_err(|error| format!("git: {error}"))?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    // Both pipes are drained while git runs, so a large log cannot block it.
    // A reader that cannot protect its thread drops its pipe unread, and the
    // run fails below.
    let out = std::thread::spawn(move || {
        crate::thread_protection::protect_current_thread()?;
        Ok::<_, std::io::Error>(keep_output(&mut stdout, GIT_MAX_OUTPUT))
    });
    let err = std::thread::spawn(move || {
        crate::thread_protection::protect_current_thread()?;
        Ok::<_, std::io::Error>(keep_output(&mut stderr, GIT_MAX_OUTPUT))
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(error) => return Err(format!("git: {error}")),
        }
    };
    // A reader that panicked counts as one that read nothing.
    let stdout = out.join().unwrap_or_else(|_| Ok(Vec::new()));
    let stderr = err.join().unwrap_or_else(|_| Ok(Vec::new()));
    let (stdout, stderr) = match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => (stdout, String::from_utf8_lossy(&stderr).into_owned()),
        (Err(error), _) | (_, Err(error)) => return Err(format!("git: {error}")),
    };
    match status {
        None => Err("git log timed out".to_owned()),
        Some(status) if !status.success() => Err(stderr),
        Some(_) if stdout.len() > GIT_MAX_OUTPUT => Err("git log printed too much".to_owned()),
        Some(_) => Ok(String::from_utf8_lossy(&stdout).into_owned()),
    }
}

/// `parseGitLogOutput`: records end at the record separator; a body may hold
/// further field separators, so only the first four split.
fn parse_log(stdout: &str) -> Vec<Commit> {
    let mut commits = Vec::new();
    for record in stdout.split(RECORD_SEPARATOR) {
        let record = record.trim_start();
        if record.is_empty() {
            continue;
        }
        let fields: Vec<&str> = record.splitn(5, FIELD_SEPARATOR).collect();
        let [sha, subject, author, time, body] = fields[..] else {
            continue;
        };
        let (sha, subject, author, body) = (sha.trim(), subject.trim(), author.trim(), body.trim());
        let Some(seconds) = time
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|seconds| *seconds > 0)
        else {
            continue;
        };
        if !is_object_name(sha) {
            continue;
        }
        commits.push(Commit {
            sha: sha.to_owned(),
            message: if body.is_empty() {
                subject.to_owned()
            } else {
                format!("{subject}\n\n{body}")
            },
            author: (!author.is_empty()).then(|| author.to_owned()),
            committed_at_ms: seconds * 1000,
        });
    }
    commits
}

/// A full object name: 40 hex digits, or 64 in a SHA-256 repository.
fn is_object_name(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64)
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// `Date.toISOString()` for a time in milliseconds (RFC 3339, UTC, to the
/// millisecond, ending in `Z`): what `git log --since` reads, and how a
/// view's confirmation line states when the view was handed over.
pub(crate) fn iso_8601(ms: i64) -> String {
    let (days, rest) = (ms.div_euclid(DAY_MS), ms.rem_euclid(DAY_MS));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::sync::Arc;

    mod commit_store;
    mod memory_drain;

    fn scratch(name: &str) -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ck-mc-upkeep-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn database(dir: &Path) -> ContextDb {
        ContextDb::create_for_tests(&dir.join("context.db")).unwrap()
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(repo)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn repository(dir: &Path, subjects: &[&str]) -> std::path::PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        for subject in subjects {
            git(&repo, &["commit", "-q", "--allow-empty", "-m", subject]);
        }
        repo
    }

    /// An embeddings endpoint answering one vector per input, counting
    /// requests and the inputs they carried.
    async fn endpoint() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        endpoint_refusing(400, |_| false).await
    }

    /// [`endpoint`], answering `status` to a request that carries a text
    /// `refused` names.
    async fn endpoint_refusing(
        status: u16,
        refused: impl Fn(&str) -> bool + Send + 'static,
    ) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (requests, inputs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (request_count, input_count) = (Arc::clone(&requests), Arc::clone(&inputs));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 8192];
                let body = loop {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break None;
                    }
                    raw.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    let Some(end) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = text[..end]
                        .lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::to_owned)
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if raw.len() >= end + 4 + length {
                        break Some(text[end + 4..].to_owned());
                    }
                };
                let Some(body) = body else { continue };
                let request: serde_json::Value = serde_json::from_str(&body).unwrap();
                let count = request["input"].as_array().map_or(0, Vec::len);
                request_count.fetch_add(1, Ordering::SeqCst);
                input_count.fetch_add(count, Ordering::SeqCst);
                let refuse = request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|text| refused(text.as_str().unwrap()));
                if refuse {
                    let response = format!(
                        "HTTP/1.1 {status} No\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    continue;
                }
                let data: Vec<_> = (0..count)
                    .map(|index| serde_json::json!({"index": index, "embedding": [1.0, index as f64]}))
                    .collect();
                let body = serde_json::json!({"model": "mock-embed", "data": data}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (format!("http://{address}"), requests, inputs)
    }

    fn add_memory(db: &ContextDb, project: &str, content: &str, status: &str) -> i64 {
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash, status, \
                 first_seen_at, created_at, updated_at, last_seen_at) \
                 VALUES ('project', ?1, 'swe:architecture', 'ARCHITECTURE', ?2, ?3, ?4, 1, 1, 1, 1)",
                params![project, content, format!("hash:{content}"), status],
            )
            .unwrap();
            conn.last_insert_rowid()
        })
    }

    fn count(db: &ContextDb, sql: &str) -> i64 {
        db.with_connection(|conn| conn.query_row(sql, [], |row| row.get(0)).unwrap())
    }

    const PROJECT: &str = "pj-upkeep";

    #[tokio::test]
    async fn upkeep_embeds_workspace_facts_without_any_recent_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        let (url, requests, inputs) = endpoint().await;
        let fact = add_memory(
            &db,
            "pj-dormant",
            "Use the shared check-in desk.",
            "permanent",
        );
        let archived = add_memory(
            &db,
            "pj-dormant",
            "The desk used to be downstairs.",
            "archived",
        );
        add_memory(
            &db,
            "pj-dormant",
            "The private project uses desk B.",
            "active",
        );
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memories SET level='workspace', owner_id='team', source_project_id='pj-dormant'
                 WHERE id IN (?1, ?2)",
                params![fact, archived],
            ).unwrap();
        });
        let config_path = dir.path().join("magic-context.jsonc");
        std::fs::write(&config_path, serde_json::json!({
            "embedding": {"provider": "openai-compatible", "endpoint": url, "model": "mock-embed"},
        }).to_string()).unwrap();
        let config = crate::config::Config::Files(
            crate::config::Loader::with_user_path(config_path)
                .with_vault(crate::vault::Vault::none()),
        );
        let client = crate::transport::SubcRunnerClient::new(
            "unused-connection-file".into(),
            Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
        );
        let module = crate::module::Module::new(client, config, Some(db), None);
        assert!(
            module.run_upkeep().await.is_empty(),
            "no project upkeep ran"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(inputs.load(Ordering::SeqCst), 1);
        let conn = Connection::open(path).unwrap();
        let embedded: i64 = conn
            .query_row("SELECT memory_id FROM memory_embeddings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(embedded, fact);
    }

    /// A workspace head's chat has no project, so the memories it saves for
    /// itself are its own. They get vectors from the person's provider, and
    /// the same chat finds them by meaning. Turning embedding or memory off
    /// holds for them too, and a sensitive one is embedded as a sensitive
    /// workspace memory is: who may see it is decided when it is read.
    #[tokio::test]
    async fn a_workspace_heads_own_memories_are_found_by_meaning() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let (url, requests, _) = endpoint().await;
        let add = |level: &str, owner: &str, content: &str, sensitive: bool| {
            let id = add_memory(&db, owner, content, "active");
            db.with_connection(|conn| {
                conn.execute(
                    "UPDATE memories SET level = ?2, sensitive = ?3 WHERE id = ?1",
                    params![id, level, sensitive],
                )
                .unwrap()
            });
            id
        };
        let own = add(
            "agent",
            "agent_1",
            "Deliveries use the narrow bridge.",
            false,
        );
        let own_sensitive = add("agent", "agent_1", "The code for the gate.", true);
        let shared_sensitive = add("workspace", "team", "The code for the desk.", true);
        let project = add("project", PROJECT, "The project uses desk B.", false);
        let provider = Provider::for_test(&url, "mock-embed");
        for off in [
            crate::pass::Settings {
                embedding: None,
                ..Default::default()
            },
            crate::pass::Settings {
                embedding: Some(provider.clone()),
                memory_enabled: false,
                ..Default::default()
            },
        ] {
            assert_eq!(run_workspace(&db, &off).await, 0);
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        let user = crate::pass::Settings {
            embedding: Some(provider.clone()),
            ..Default::default()
        };
        assert_eq!(run_workspace(&db, &user).await, 3);
        let model = provider.model_id();
        db.with_connection(|conn| {
            let embedded: Vec<i64> = conn
                .prepare("SELECT memory_id FROM memory_embeddings ORDER BY memory_id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(embedded, [own, own_sensitive, shared_sensitive]);
            assert!(!embedded.contains(&project));
            let (hits, _) = crate::search::sources::search_memories(
                conn,
                crate::search::sources::MemoryOwners {
                    project: None,
                    workspace: None,
                    agent: Some("agent_1"),
                    reader: &Default::default(),
                },
                "routing shipments",
                10,
                &Default::default(),
                None,
                Some(crate::search::sources::Semantic {
                    vector: &[1.0, 0.0],
                    model_id: &model,
                    chunk_model_id: "",
                }),
                None,
            );
            assert!(hits.iter().any(|hit| hit.id == own), "{hits:?}");
        });
    }

    #[tokio::test]
    async fn missing_root_is_quiet_until_the_folder_returns() {
        let dir = scratch("missing-root");
        let db = database(&dir);
        let root = dir.join("repo");
        let project = format!("pj-missing-{}", dir.display());
        let plan = Plan {
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 2000,
            }),
            ..Plan::default()
        };
        let logs = crate::test_log::capture();
        let skip = format!(
            "ck-mc: skipping commit sweep because the project root is missing project={project}"
        );
        let now = 1_800_000_000_000;
        for _ in 0..3 {
            let report = run_project(&db, &project, &root, &plan, &|| now).await;
            assert_eq!(report, Report::default(), "missing roots must not run git");
        }
        assert_eq!(logs.count(&skip), 1, "{}", logs.text());
        assert_eq!(logs.count("INFO"), 1, "{}", logs.text());
        assert_eq!(logs.count("WARN"), 0, "{}", logs.text());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM git_sweep_coordinator"), 0);

        repository(&dir, &["restored"]);
        let report = run_project(&db, &project, &root, &plan, &|| now).await;
        assert!(
            matches!(report.sweep, Some(Sweep::Indexed { inserted: 1, .. })),
            "{report:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
        for _ in 0..2 {
            assert_eq!(
                run_project(&db, &project, &root, &plan, &|| now).await,
                Report::default()
            );
        }
        assert_eq!(logs.count(&skip), 2, "{}", logs.text());
        assert_eq!(logs.count("INFO"), 2, "{}", logs.text());
        assert_eq!(logs.count("WARN"), 0, "{}", logs.text());
    }

    #[tokio::test]
    async fn existing_root_with_a_git_error_still_warns() {
        let dir = scratch("git-error");
        let db = database(&dir);
        let root = repository(&dir, &["first"]);
        std::fs::write(root.join(".git/config"), "[invalid config").unwrap();
        let plan = Plan {
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 2000,
            }),
            ..Plan::default()
        };
        let logs = crate::test_log::capture();
        let report = run_project(&db, "pj-git-error", &root, &plan, &|| 1).await;
        assert!(matches!(report.sweep, Some(Sweep::Failed(_))), "{report:?}");
        assert_eq!(
            logs.count("ck-mc: commit sweep failed project=pj-git-error error="),
            1,
            "{}",
            logs.text()
        );
        assert_eq!(logs.count("WARN"), 1, "{}", logs.text());
        assert_eq!(logs.count("INFO"), 0, "{}", logs.text());
    }

    #[tokio::test]
    async fn active_memories_get_vectors_under_the_plugins_model_id() {
        let dir = scratch("memories");
        let db = database(&dir);
        let (url, requests, _) = endpoint().await;
        let provider = Provider::for_test(&url, "mock-embed");
        let first = add_memory(&db, PROJECT, "The store is SQLite.", "active");
        add_memory(&db, PROJECT, "Old rule.", "archived");
        add_memory(&db, "pj-other", "Another project's rule.", "active");
        let plan = Plan {
            memory: true,
            embedding: Some(provider.clone()),
            git: None,
        };
        let report = run_project(&db, PROJECT, &dir, &plan, &|| 1_000).await;
        assert_eq!(report.memories_embedded, 1);
        let model: String = db.with_connection(|conn| {
            conn.query_row(
                "SELECT model_id FROM memory_embeddings WHERE memory_id = ?1",
                params![first],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(model, provider.model_id());
        // Nothing is left to embed, so the next run sends nothing.
        let again = run_project(&db, PROJECT, &dir, &plan, &|| 1_000).await;
        assert_eq!(again.memories_embedded, 0);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // Memory switched off embeds nothing.
        let second = add_memory(&db, PROJECT, "A new rule.", "active");
        let off = Plan {
            memory: false,
            ..plan
        };
        assert_eq!(
            run_project(&db, PROJECT, &dir, &off, &|| 1_000).await,
            Report::default()
        );
        assert_eq!(
            count(
                &db,
                &format!("SELECT COUNT(*) FROM memory_embeddings WHERE memory_id = {second}")
            ),
            0
        );
    }

    #[tokio::test]
    async fn upkeep_batches_active_and_permanent_project_memories_in_id_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let (url, requests, inputs) = endpoint().await;
        let provider = Provider::for_test(&url, "mock-embed");
        add_memory(&db, PROJECT, "An archived rule.", "archived");
        add_memory(&db, "pj-other", "Another project's rule.", "permanent");
        let ids: Vec<_> = (0..=10)
            .map(|index| {
                let status = if index % 2 == 0 {
                    "permanent"
                } else {
                    "active"
                };
                add_memory(&db, PROJECT, &format!("Rule {index}."), status)
            })
            .collect();
        let plan = Plan {
            memory: true,
            embedding: Some(provider.clone()),
            git: None,
        };
        let embeddings = || {
            db.with_connection(|conn| {
                conn.prepare("SELECT memory_id, embedding FROM memory_embeddings WHERE model_id = ?1 ORDER BY memory_id")
                    .unwrap()
                    .query_map([provider.model_id()], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap()
            })
        };
        let run = || run_project(&db, PROJECT, dir.path(), &plan, &|| 1_000);

        assert_eq!(run().await.memories_embedded, 11);
        // The endpoint numbers the vectors within each request. The index
        // resets on the second request, which must contain only the last id.
        let expected = ids
            .into_iter()
            .enumerate()
            .map(|(index, id)| (id, encode(&[1.0, (index % 10) as f32])))
            .collect::<Vec<_>>();
        assert_eq!(embeddings(), expected);
        assert_eq!(run().await.memories_embedded, 0);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(inputs.load(Ordering::SeqCst), 11);
    }

    #[tokio::test]
    async fn a_memory_edited_while_its_vector_was_computed_keeps_none() {
        let dir = scratch("edited");
        let db = database(&dir);
        let (url, _, _) = endpoint().await;
        let id = add_memory(&db, PROJECT, "Before.", "active");
        let rows = [(id, "Before.".to_owned(), "hash:Before.".to_owned())];
        // The memory changes between the read and the save.
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memories SET content = 'After.', normalized_hash = 'hash:After.' WHERE id = ?1",
                params![id],
            )
            .unwrap()
        });
        let provider = Provider::for_test(&url, "mock-embed");
        let vectors = provider
            .embed_documents(&[rows[0].1.clone()])
            .await
            .unwrap();
        let saved = db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO memory_embeddings (memory_id, embedding, model_id) \
                 SELECT ?1, ?2, ?3 FROM memories WHERE id = ?1 AND normalized_hash = ?4 \
                 ON CONFLICT(memory_id, model_id) DO UPDATE SET embedding = excluded.embedding",
                params![
                    id,
                    encode(vectors[0].as_ref().unwrap()),
                    provider.model_id(),
                    rows[0].2
                ],
            )
            .unwrap()
        });
        assert_eq!(saved, 0);
        // The next run embeds the new text.
        let plan = Plan {
            memory: true,
            embedding: Some(provider),
            git: None,
        };
        assert_eq!(
            run_project(&db, PROJECT, &dir, &plan, &|| 1)
                .await
                .memories_embedded,
            1
        );
    }

    #[tokio::test]
    async fn a_sweep_indexes_new_commits_once_per_cooldown_and_then_only_new_ones() {
        let dir = scratch("sweep");
        let db = database(&dir);
        let repo = repository(&dir, &["first", "second", "third"]);
        let now = Arc::new(AtomicI64::new(1_800_000_000_000));
        let clock = {
            let now = Arc::clone(&now);
            move || now.load(Ordering::SeqCst)
        };
        let plan = Plan {
            memory: false,
            embedding: None,
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 2000,
            }),
        };
        let report = run_project(&db, PROJECT, &repo, &plan, &clock).await;
        assert!(
            matches!(
                report.sweep,
                Some(Sweep::Indexed {
                    scanned: 3,
                    inserted: 3,
                    updated: 0,
                    evicted: 0,
                    embedded: 0
                })
            ),
            "{report:?}"
        );
        // The commit search index picked them up through its triggers.
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM git_commits_fts WHERE git_commits_fts MATCH 'second'"
            ),
            1
        );
        // Within the cooldown nothing runs, here or in any other process.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "fourth"]);
        now.fetch_add(SWEEP_COOLDOWN_MS - 1, Ordering::SeqCst);
        assert_eq!(
            run_project(&db, PROJECT, &repo, &plan, &clock).await.sweep,
            Some(Sweep::Cooldown)
        );
        // After it, only the new commit is stored. (The read skips history
        // reachable from the newest indexed commit; commits made within one
        // second tie on time, so which of them counts as newest falls to the
        // sha, as in the plugin, and a few known ones may be read again. The
        // upsert skips them.)
        now.fetch_add(1, Ordering::SeqCst);
        let report = run_project(&db, PROJECT, &repo, &plan, &clock).await;
        assert!(
            matches!(
                report.sweep,
                Some(Sweep::Indexed {
                    inserted: 1,
                    updated: 0,
                    ..
                })
            ),
            "{report:?}"
        );
        let message: String = db.with_connection(|conn| {
            conn.query_row(
                "SELECT message FROM git_commits ORDER BY committed_at DESC, rowid DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap()
        });
        assert_eq!(message, "fourth");
    }

    #[tokio::test]
    async fn another_processs_live_lease_is_left_alone() {
        let dir = scratch("lease");
        let db = database(&dir);
        let repo = repository(&dir, &["only"]);
        let now = 1_800_000_000_000;
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO git_sweep_coordinator (project_path, lease_holder, lease_expires_at, last_swept_at) \
                 VALUES (?1, 'plugin-process', ?2, NULL)",
                params![PROJECT, now + 1],
            )
            .unwrap()
        });
        let plan = Plan {
            memory: false,
            embedding: None,
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 2000,
            }),
        };
        assert_eq!(
            run_project(&db, PROJECT, &repo, &plan, &|| now).await.sweep,
            Some(Sweep::LeaseHeld)
        );
        assert_eq!(count(&db, "SELECT COUNT(*) FROM git_commits"), 0);
        // A lapsed lease is taken over.
        let report = run_project(&db, PROJECT, &repo, &plan, &|| now + 1).await;
        assert!(
            matches!(report.sweep, Some(Sweep::Indexed { inserted: 1, .. })),
            "{report:?}"
        );
    }

    #[tokio::test]
    async fn a_folder_without_commits_is_parked_for_a_day() {
        let dir = scratch("parked");
        let db = database(&dir);
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let plan = Plan {
            memory: false,
            embedding: None,
            git: Some(GitIndexing {
                since_days: 365,
                max_commits: 2000,
            }),
        };
        let now = 1_800_000_000_000;
        assert_eq!(
            run_project(&db, PROJECT, &plain, &plan, &|| now)
                .await
                .sweep,
            Some(Sweep::Parked)
        );
        let swept = count(&db, "SELECT last_swept_at FROM git_sweep_coordinator");
        assert_eq!(swept, now + NON_INDEXABLE_REPROBE_MS - SWEEP_COOLDOWN_MS);
        let later = now + NON_INDEXABLE_REPROBE_MS - 1;
        assert_eq!(
            run_project(&db, PROJECT, &plain, &plan, &|| later)
                .await
                .sweep,
            Some(Sweep::Cooldown)
        );
    }

    #[test]
    fn git_runs_in_english_so_its_errors_can_be_read() {
        let command = git_command(Path::new("/"), &["log".to_owned()]);
        assert!(command
            .get_envs()
            .any(|(name, value)| name == "LC_ALL" && value == Some("C".as_ref())));
    }

    #[tokio::test]
    async fn commits_get_vectors_and_a_lowered_cap_evicts_the_oldest() {
        let dir = scratch("cap");
        let db = database(&dir);
        let repo = repository(&dir, &["one", "two", "three"]);
        let (url, requests, inputs) = endpoint().await;
        let provider = Provider::for_test(&url, "mock-embed");
        let mut plan = Plan {
            memory: false,
            embedding: Some(provider.clone()),
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 3,
            }),
        };
        let now = 1_800_000_000_000;
        let report = run_project(&db, PROJECT, &repo, &plan, &|| now).await;
        assert!(
            matches!(
                report.sweep,
                Some(Sweep::Indexed {
                    inserted: 3,
                    evicted: 0,
                    embedded: 3,
                    ..
                })
            ),
            "{report:?}"
        );
        assert_eq!(
            count(
                &db,
                &format!(
                    "SELECT COUNT(*) FROM git_commit_embeddings WHERE model_id = '{}'",
                    provider.model_id()
                )
            ),
            3
        );
        // All three went in one request.
        assert_eq!(
            (
                requests.load(Ordering::SeqCst),
                inputs.load(Ordering::SeqCst)
            ),
            (1, 3)
        );
        // A lower cap evicts on the next sweep even with nothing new to read.
        // The three commits share one second, so the order falls to the sha,
        // as in the plugin.
        let newest_two: Vec<String> = db.with_connection(|conn| {
            let mut statement = conn
                .prepare("SELECT sha FROM git_commits ORDER BY committed_at DESC, sha DESC LIMIT 2")
                .unwrap();
            let rows = statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            rows
        });
        plan.git = Some(GitIndexing {
            since_days: 3650,
            max_commits: 2,
        });
        let later = now + SWEEP_COOLDOWN_MS;
        let report = run_project(&db, PROJECT, &repo, &plan, &|| later).await;
        assert!(
            matches!(
                report.sweep,
                Some(Sweep::Indexed {
                    inserted: 0,
                    evicted: 1,
                    ..
                })
            ),
            "{report:?}"
        );
        let kept: Vec<String> = db.with_connection(|conn| {
            let mut statement = conn
                .prepare("SELECT sha FROM git_commits ORDER BY committed_at DESC, sha DESC")
                .unwrap();
            let rows = statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            rows
        });
        assert_eq!(kept, newest_two);
    }

    /// The messages of the commits that have no vector.
    fn unembedded(db: &ContextDb) -> Vec<String> {
        db.with_connection(|conn| {
            conn.prepare(
                "SELECT trim(message) FROM git_commits
                  WHERE sha NOT IN (SELECT sha FROM git_commit_embeddings) ORDER BY message",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        })
    }

    /// An endpoint refuses a whole request for one text over its input limit.
    /// Every other memory and commit still gets its vector, and each round
    /// asks for the refused text again.
    #[tokio::test]
    async fn one_refused_text_keeps_only_itself_from_getting_a_vector() {
        for status in [400, 413, 422] {
            let dir = scratch("refused");
            let db = database(&dir);
            let now = 1_800_000_000_000;
            let repo = imported_repository(&dir, 20, now / 1000 - 3600);
            let (url, requests, _) = endpoint_refusing(status, |text| {
                text == "Rule 3." || text.starts_with("commit 0010")
            })
            .await;
            let ids: Vec<i64> = (0..25)
                .map(|index| add_memory(&db, PROJECT, &format!("Rule {index}."), "active"))
                .collect();
            let plan = Plan {
                memory: true,
                embedding: Some(Provider::for_test(&url, "mock-embed")),
                git: Some(GitIndexing {
                    since_days: 3650,
                    max_commits: 2000,
                }),
            };
            let report = run_project(&db, PROJECT, &repo, &plan, &|| now).await;
            assert_eq!(report.memories_embedded, 24, "{status}");
            assert!(
                matches!(report.sweep, Some(Sweep::Indexed { embedded: 19, .. })),
                "{status}: {report:?}"
            );
            // Three pages of memories, two of commits, and the first page of
            // each once more, text by text.
            assert_eq!(requests.load(Ordering::SeqCst), 3 + 10 + 2 + 16);
            assert_eq!(
                count(
                    &db,
                    &format!(
                        "SELECT COUNT(*) FROM memory_embeddings WHERE memory_id = {}",
                        ids[3]
                    )
                ),
                0
            );
            assert_eq!(unembedded(&db), ["commit 0010"]);
            let later = now + SWEEP_COOLDOWN_MS;
            run_project(&db, PROJECT, &repo, &plan, &|| later).await;
            assert_eq!(requests.load(Ordering::SeqCst), 31 + 2);
        }
    }

    /// Only a refusal of the content is worth asking again for each text. Any
    /// other failure would meet them all, so it ends the round at once.
    #[tokio::test]
    async fn any_other_failure_ends_the_round_after_one_request() {
        for status in [401, 403, 404, 429, 500] {
            let dir = scratch("failing");
            let db = database(&dir);
            let (url, requests, _) = endpoint_refusing(status, |_| true).await;
            for index in 0..25 {
                add_memory(&db, PROJECT, &format!("Rule {index}."), "active");
            }
            let plan = Plan {
                memory: true,
                embedding: Some(Provider::for_test(&url, "mock-embed")),
                git: None,
            };
            let report = run_project(&db, PROJECT, &dir, &plan, &|| 1).await;
            assert_eq!(report.memories_embedded, 0);
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{status}");
        }
    }

    /// An endpoint that refuses everything, as one does for a wrong model name,
    /// is asked text by text once. After that each round costs one request for
    /// the memories and one for the commits, and the log names the status once.
    #[tokio::test]
    async fn an_endpoint_that_refuses_everything_is_asked_text_by_text_once() {
        let dir = scratch("refuses-all");
        let db = database(&dir);
        let now = 1_800_000_000_000;
        let repo = imported_repository(&dir, 20, now / 1000 - 3600);
        let (url, requests, _) = endpoint_refusing(400, |_| true).await;
        for index in 0..25 {
            add_memory(&db, PROJECT, &format!("Rule {index}."), "active");
        }
        let plan = Plan {
            memory: true,
            embedding: Some(Provider::for_test(&url, "no-such-model")),
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 2000,
            }),
        };
        let logs = crate::test_log::capture();
        let mut rounds = Vec::new();
        for round in 0..4 {
            let at = now + round * SWEEP_COOLDOWN_MS;
            let report = run_project(&db, PROJECT, &repo, &plan, &|| at).await;
            assert_eq!(report.memories_embedded, 0);
            rounds.push(requests.swap(0, Ordering::SeqCst));
        }
        // The first page of memories and its ten texts, and one batch of
        // commits.
        assert_eq!(rounds, [1 + 10 + 1, 2, 2, 2]);
        let refusal = "ck-mc: the embedding endpoint refused a request for its content";
        assert_eq!(logs.count(refusal), 1, "{}", logs.text());
        assert_eq!(logs.count("status=400"), 1, "{}", logs.text());
        assert_eq!(logs.count("failed or timed out"), 0, "{}", logs.text());
    }

    /// The person lowers `max_input_tokens`, as the log line about a refusal
    /// suggests. The texts are cut shorter then, so the next round sends all of
    /// them, those of the refused page first.
    #[tokio::test]
    async fn refused_texts_are_sent_again_once_the_input_limit_changes() {
        let dir = scratch("refused-limit");
        let db = database(&dir);
        let (url, _, _) = endpoint_refusing(400, |text| text.len() > 40).await;
        for index in 0..12 {
            let text = format!("Rule {index}: {}", "word ".repeat(20));
            add_memory(&db, PROJECT, &text, "active");
        }
        let mut saved = Vec::new();
        for limit in [1_000, 10] {
            let user = serde_json::json!({"embedding": {
                "provider": "openai-compatible", "endpoint": url, "model": "mock-embed",
                "max_input_tokens": limit,
            }});
            let plan = Plan {
                memory: true,
                embedding: Provider::from_tiers(&user, &serde_json::json!({}), Path::new("unused")),
                git: None,
            };
            assert!(plan.embedding.is_some());
            let report = run_project(&db, PROJECT, &dir, &plan, &|| 1).await;
            saved.push(report.memories_embedded);
        }
        assert_eq!(saved, [0, 12]);
    }

    /// The newest commits are nearly all ones the endpoint refuses, more than
    /// one batch of them. The older ones still get their vectors: a sweep stops
    /// at the second refused batch, and the next one starts there.
    #[tokio::test]
    async fn refused_commits_at_the_front_do_not_starve_older_ones() {
        let dir = scratch("refused-front");
        let db = database(&dir);
        let now = 1_800_000_000_000;
        let commits: Vec<Commit> = (0..60)
            .map(|index| Commit {
                sha: format!("{index:040x}"),
                message: format!("commit {index:04}"),
                author: None,
                committed_at_ms: now - index * 60_000,
            })
            .collect();
        db.with_connection(|conn| store_commits(conn, PROJECT, &commits, 2000, now))
            .unwrap();
        let holder = "ck-mc-test-holder";
        db.with_connection(|conn| acquire_lease(conn, PROJECT, holder, now))
            .unwrap();
        // All but one commit in each of the first two batches, and one commit
        // of the third.
        let refused = |text: &str| {
            text < "commit 0032" && text != "commit 0015" && text != "commit 0031"
                || text == "commit 0040"
        };
        let (url, requests, _) = endpoint_refusing(400, refused).await;
        let provider = Provider::for_test(&url, "mock-embed");
        let mut sweeps = Vec::new();
        for _ in 0..4 {
            let saved = embed_commits(&db, PROJECT, holder, &provider, &|| now).await;
            sweeps.push((saved, requests.swap(0, Ordering::SeqCst)));
        }
        assert_eq!(
            sweeps,
            [
                // The first batch, text by text, and the second once.
                (1, 1 + 16 + 1),
                // The second batch, text by text, and the third once.
                (1, 1 + 16 + 1),
                // The third batch, text by text, and the rest.
                (15 + 12, 1 + 16 + 1),
                // From the front again: only refused ones are left, and a
                // batch with none that passes ends the sweep.
                (0, 1 + 16),
            ]
        );
        let left = unembedded(&db);
        assert_eq!(left.len(), 31);
        assert!(left.iter().all(|message| refused(message)), "{left:?}");
    }

    /// A whole batch of refused commits ends the sweep, and the next one starts
    /// behind it.
    #[tokio::test]
    async fn a_sweep_after_a_wholly_refused_batch_starts_behind_it() {
        let dir = scratch("refused-batch");
        let db = database(&dir);
        let now = 1_800_000_000_000;
        let commits: Vec<Commit> = (0..40)
            .map(|index| Commit {
                sha: format!("{index:040x}"),
                message: format!("commit {index:04}"),
                author: None,
                committed_at_ms: now - index * 60_000,
            })
            .collect();
        db.with_connection(|conn| store_commits(conn, PROJECT, &commits, 2000, now))
            .unwrap();
        let holder = "ck-mc-test-holder";
        db.with_connection(|conn| acquire_lease(conn, PROJECT, holder, now))
            .unwrap();
        let (url, requests, _) = endpoint_refusing(400, |text| text < "commit 0016").await;
        let provider = Provider::for_test(&url, "mock-embed");
        let mut sweeps = Vec::new();
        for _ in 0..3 {
            let saved = embed_commits(&db, PROJECT, holder, &provider, &|| now).await;
            sweeps.push((saved, requests.swap(0, Ordering::SeqCst)));
        }
        // The last sweep starts at the front again, where the refused commits
        // are left out for now.
        assert_eq!(sweeps, [(0, 1 + 16), (24, 2), (0, 0)]);
    }

    /// A batch sent text by text takes longer, so the sweep's lease is renewed
    /// between the texts, and a sweep that lost it sends no more.
    #[tokio::test]
    async fn a_sweep_that_loses_its_lease_stops_between_refused_texts() {
        let dir = scratch("refused-lease");
        let db = database(&dir);
        let now = 1_800_000_000_000;
        let commits: Vec<Commit> = (0..16)
            .map(|index| Commit {
                sha: format!("{index:040x}"),
                message: format!("commit {index:04}"),
                author: None,
                committed_at_ms: now - index * 60_000,
            })
            .collect();
        db.with_connection(|conn| store_commits(conn, PROJECT, &commits, 2000, now))
            .unwrap();
        let holder = "ck-mc-test-holder";
        db.with_connection(|conn| acquire_lease(conn, PROJECT, holder, now))
            .unwrap();
        let (url, requests, _) = endpoint_refusing(400, |text| text == "commit 0000").await;
        let provider = Provider::for_test(&url, "mock-embed");
        // Every second look at the clock is almost a lease later, so only
        // renewing at each text keeps the lease. The seventh look is past
        // its end.
        let looks = AtomicI64::new(0);
        let clock = || {
            let look = looks.fetch_add(1, Ordering::SeqCst);
            now + look / 2 * (LEASE_TTL_MS - 1) + if look < 6 { 0 } else { LEASE_TTL_MS }
        };
        embed_commits(&db, PROJECT, holder, &provider, &clock).await;
        // The batch, and one text at each of the first six looks.
        assert_eq!(requests.load(Ordering::SeqCst), 1 + 6);
    }

    /// Two projects can be clones of one repository (a fork, or a clone
    /// without an origin). Each project's sweep stores the shared commits
    /// as its own, with their vectors, and `ctx_search`'s commit source
    /// finds them in each, by words and by meaning.
    #[tokio::test]
    async fn two_projects_sharing_history_each_index_and_find_the_commits() {
        let dir = scratch("shared");
        let db = database(&dir);
        let repo = repository(
            &dir,
            &["Fix the zebra parser crash", "Add the release checklist"],
        );
        let (url, _, _) = endpoint().await;
        let provider = Provider::for_test(&url, "mock-embed");
        let plan = Plan {
            memory: false,
            embedding: Some(provider.clone()),
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 2000,
            }),
        };
        let now = 1_800_000_000_000;
        let projects = [PROJECT, "pj-upkeep-fork"];
        for project in projects {
            let report = run_project(&db, project, &repo, &plan, &|| now).await;
            assert!(
                matches!(
                    report.sweep,
                    Some(Sweep::Indexed {
                        inserted: 2,
                        embedded: 2,
                        ..
                    })
                ),
                "{project}: {report:?}"
            );
        }
        let model_id = provider.model_id();
        let seen = std::collections::BTreeMap::new();
        for project in projects {
            for (query, semantic, lane) in [
                // Only stemming matches "zebras crashes", so the hit comes
                // from the project's own full-text entry.
                ("zebras crashes", None, "match=fts"),
                (
                    "unrelated words",
                    Some(crate::search::sources::Semantic {
                        vector: &[1.0, 0.0],
                        model_id: &model_id,
                        chunk_model_id: "",
                    }),
                    "match=semantic",
                ),
            ] {
                let scope = crate::search::Scope {
                    harness: "mock",
                    session: "ses-shared",
                    project: Some(project),
                    workspace: None,
                    agent: None,
                    memory_reader: Default::default(),
                    cutoff: i64::MAX,
                    visible_messages: None,
                    visible_summaries: Vec::new(),
                    seen: &seen,
                    memory_enabled: false,
                    git_commits_enabled: true,
                    git_repository: Some(true),
                    semantic,
                };
                let input = serde_json::json!({"query": query, "sources": ["git_commit"]});
                let output = db
                    .with_connection(|conn| crate::search::run(conn, &scope, &input))
                    .unwrap();
                assert!(
                    output.contains("[git_commit]")
                        && output.contains(lane)
                        && output.contains("Fix the zebra parser crash"),
                    "{project}, {query}: {output}"
                );
            }
        }
    }

    #[test]
    fn the_log_parser_keeps_a_body_with_separators_and_skips_broken_records() {
        let sha = "a".repeat(40);
        let out = format!(
            "{sha}\u{1f}Subject\u{1f}me@example.com\u{1f}1700000000\u{1f}Body\u{1f}more\u{1e}\n\
             nothex\u{1f}Bad\u{1f}x\u{1f}1700000000\u{1f}\u{1e}\n\
             {sha}\u{1f}No time\u{1f}x\u{1f}0\u{1f}\u{1e}\n"
        );
        assert_eq!(
            parse_log(&out),
            vec![Commit {
                sha,
                message: "Subject\n\nBody\u{1f}more".to_owned(),
                author: Some("me@example.com".to_owned()),
                committed_at_ms: 1_700_000_000_000,
            }]
        );
    }

    #[test]
    fn times_print_as_javascript_iso_strings() {
        assert_eq!(iso_8601(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_8601(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
        assert_eq!(iso_8601(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    /// A repository of `count` commits named `commit 0000` (the oldest)
    /// onward, a minute apart, the newest at `newest_at_s`, written by
    /// `git fast-import` in well under a second.
    fn imported_repository(dir: &Path, count: usize, newest_at_s: i64) -> std::path::PathBuf {
        use std::io::Write;
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let mut stream = String::new();
        for index in 0..count {
            let message = format!("commit {index:04}\n");
            let at = newest_at_s - (count - 1 - index) as i64 * 60;
            stream.push_str(&format!(
                "commit refs/heads/main\nmark :{}\ncommitter Test <test@example.com> {at} +0000\ndata {}\n{message}",
                index + 1,
                message.len()
            ));
            if index > 0 {
                stream.push_str(&format!("from :{index}\n"));
            }
            stream.push('\n');
        }
        let mut child = Command::new("git")
            .args(["fast-import", "--quiet"])
            .current_dir(&repo)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stream.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        repo
    }

    #[tokio::test]
    async fn a_sweep_stopped_between_batches_stores_the_rest_on_the_next_round() {
        let dir = scratch("batched");
        let db = database(&dir);
        let now = 1_800_000_000_000;
        let repo = imported_repository(&dir, 450, now / 1000 - 3600);
        let plan = Plan {
            memory: false,
            embedding: None,
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits: 2000,
            }),
        };
        // Storing commit 0220 fails, which ends the sweep in its second
        // batch, however the batches are ordered.
        db.with_connection(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER interrupt BEFORE INSERT ON git_commits
                  WHEN NEW.message LIKE 'commit 0220%'
                 BEGIN SELECT RAISE(ABORT, 'interrupted'); END",
            )
            .unwrap()
        });
        let report = run_project(&db, PROJECT, &repo, &plan, &|| now).await;
        assert!(matches!(report.sweep, Some(Sweep::Failed(_))), "{report:?}");
        // The first batch, the 200 oldest commits, was committed on its own.
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM git_commits WHERE message < 'commit 0200'"
            ),
            STORE_BATCH as i64
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM git_commits"),
            STORE_BATCH as i64
        );
        db.with_connection(|conn| conn.execute_batch("DROP TRIGGER interrupt").unwrap());
        // The next round reads the history after the newest commit stored,
        // which holds every commit the first round left out.
        let report = run_project(&db, PROJECT, &repo, &plan, &|| now).await;
        assert!(
            matches!(
                report.sweep,
                Some(Sweep::Indexed {
                    inserted: 250,
                    updated: 0,
                    evicted: 0,
                    ..
                })
            ),
            "{report:?}"
        );
        assert_eq!(count(&db, "SELECT COUNT(*) FROM git_commits"), 450);
    }

    #[tokio::test]
    async fn a_sweep_with_nothing_new_still_evicts_past_a_lowered_cap() {
        let dir = scratch("nothing-new");
        let db = database(&dir);
        let now = 1_800_000_000_000;
        // A minute apart, so the newest commit stored is the branch's tip and
        // the next sweep reads nothing.
        let repo = imported_repository(&dir, 3, now / 1000 - 3600);
        let plan = |max_commits| Plan {
            memory: false,
            embedding: None,
            git: Some(GitIndexing {
                since_days: 3650,
                max_commits,
            }),
        };
        let report = run_project(&db, PROJECT, &repo, &plan(3), &|| now).await;
        assert!(
            matches!(report.sweep, Some(Sweep::Indexed { inserted: 3, .. })),
            "{report:?}"
        );
        let later = now + SWEEP_COOLDOWN_MS;
        let report = run_project(&db, PROJECT, &repo, &plan(2), &|| later).await;
        assert!(
            matches!(
                report.sweep,
                Some(Sweep::Indexed {
                    scanned: 0,
                    evicted: 1,
                    ..
                })
            ),
            "{report:?}"
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM git_commits WHERE message LIKE 'commit 0000%'"
            ),
            0
        );
    }

    #[tokio::test]
    async fn a_lease_lapsed_between_batches_stops_the_store() {
        let dir = scratch("lapsed");
        let db = database(&dir);
        let now = 1_800_000_000_000;
        let holder = "ck-mc-test-holder";
        assert!(matches!(
            db.with_connection(|conn| acquire_lease(conn, PROJECT, holder, now)),
            Ok(Lease::Acquired)
        ));
        let commits: Vec<Commit> = (0..450)
            .rev()
            .map(|index| Commit {
                sha: format!("{index:040x}"),
                message: format!("commit {index:04}"),
                author: None,
                committed_at_ms: now - (450 - index) * 60_000,
            })
            .collect();
        // The first batch is stored at `now`; by the time the next one would
        // be, the lease has run out.
        let calls = AtomicUsize::new(0);
        let clock = || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                now
            } else {
                now + LEASE_TTL_MS
            }
        };
        let stored = store_in_batches(&db, PROJECT, holder, &commits, 2000, &clock).unwrap();
        assert_eq!(stored, None);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM git_commits"),
            STORE_BATCH as i64
        );
    }
}
