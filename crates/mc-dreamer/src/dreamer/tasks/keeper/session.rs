//! The scheduled keeper's logical sessions and their durable commit boundary.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use chrono::NaiveDate;
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::bench::Settings as BenchSettings;
use super::lines::{Line, Lines};
use super::mirror::Mirror;
use super::{carried, gate};
use crate::client::{Child, RunnerClient};
use crate::context_db::ContextDb;
use crate::dreamer::lab::{self, facts, frozen};
use crate::dreamer::run::{self, TaskError, TaskReply, TaskRun};
use crate::dreamer::task::{self, Batch, Task, TaskContext};
use crate::embedding::{self, Provider};
use crate::memory_profile::Profile;
use crate::routing::{self, Router};
use crate::search::lab::History;
use crate::summary::fit::Window;
use crate::summary::run::PlanRun;

use super::tools::{self, Attempt};

pub(crate) use crate::memory_categories::KEEPER_KIND as KIND;
pub(crate) const DEADLINE: Duration = Duration::from_secs(30 * 60);
const DAILY_LIMIT: usize = 240;
const COHORT_LIMIT: usize = 60;

pub(crate) struct Keeper;

impl Task for Keeper {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn sees_workspace(&self) -> bool {
        true
    }

    fn reads_guidance(&self) -> bool {
        true
    }

    fn batches(&self, _: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Err("the keeper requires its scheduled logical-session driver".into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub(crate) run: String,
    pub(crate) index: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Planned {
    pub key: Key,
    pub(crate) ids: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub key: Key,
    pub(crate) project: String,
}

/// The project's lines as a pass found them. Owns the project lock, which a
/// pass holds from here until its last use of the mirror.
pub(crate) struct Worktrees {
    pub(crate) project: String,
    pub(crate) folder: PathBuf,
    pub(crate) branches: Vec<String>,
    pub(crate) lines: Lines,
    _lock: OwnedMutexGuard<()>,
}

/// The lines together with the copy of their files that sessions read.
pub(crate) struct Pass {
    worktrees: Arc<Worktrees>,
    pub(crate) mirror: Mirror,
}

impl std::ops::Deref for Pass {
    type Target = Worktrees;

    fn deref(&self) -> &Worktrees {
        &self.worktrees
    }
}

type ProjectLocks = HashMap<String, Weak<AsyncMutex<()>>>;
static PROJECTS: LazyLock<Mutex<ProjectLocks>> = LazyLock::new(Mutex::default);

impl Pass {
    pub(super) async fn bench(
        project: String,
        folder: PathBuf,
        shown: Vec<Line>,
        cache: PathBuf,
    ) -> Result<Self, String> {
        let lock = Arc::new(AsyncMutex::new(())).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let mirror = Mirror::refresh_under(&cache, &project, &shown)?;
            let live = shown
                .iter()
                .map(|line| crate::dreamer::branches::LiveBranch {
                    name: line.name.clone(),
                    commit: line.commit.clone(),
                })
                .collect();
            Ok(Self {
                worktrees: Arc::new(Worktrees {
                    project,
                    folder,
                    branches: Vec::new(),
                    lines: Lines { live, shown },
                    _lock: lock,
                }),
                mirror,
            })
        })
        .await
        .map_err(display)?
    }

    /// Bring the copy of every shown line up to date. That lists and reads
    /// all their tracked files, so only a pass that will run a session asks.
    pub(crate) async fn refresh(worktrees: Arc<Worktrees>) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || {
            let mirror = Mirror::refresh(&worktrees.project, &worktrees.lines.shown)?;
            Ok(Self { worktrees, mirror })
        })
        .await
        .map_err(display)?
    }
}

impl Worktrees {
    pub(crate) async fn discover(
        project: String,
        folder: PathBuf,
        branches: Vec<String>,
    ) -> Result<Self, String> {
        let lock = {
            let mut projects = PROJECTS.lock().expect("keeper project locks");
            projects.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = projects.get(&project).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(AsyncMutex::new(()));
                projects.insert(project.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let lock = lock.lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let lines = Lines::discover(&folder, &branches)?;
            Ok(Self {
                project,
                folder,
                branches,
                lines,
                _lock: lock,
            })
        })
        .await
        .map_err(display)?
    }
}

pub fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub fn atomic<T>(
    db: &ContextDb,
    work: impl FnOnce(&Transaction<'_>) -> Result<T, String>,
) -> Result<T, String> {
    db.with_connection(|conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(display)?;
        let answer = work(&tx)?;
        tx.commit().map_err(display)?;
        Ok(answer)
    })
}

pub(crate) fn daily_budget_spent(
    db: &ContextDb,
    project: &str,
    date: NaiveDate,
) -> Result<bool, String> {
    db.with_connection(|conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM keeper_daily_slot_counts
              WHERE project_id=?1 AND pass_date=?2 AND charged_count>=?3)",
            params![project, date.to_string(), DAILY_LIMIT as i64],
            |row| row.get(0),
        )
    })
    .map_err(display)
}

/// The scheduler supplies candidates in selection order. Admission, the check
/// for a later pass date, and reservation happen under the same write lock.
pub(crate) fn reserve(
    db: &ContextDb,
    run: &str,
    project: &str,
    folder: &Path,
    date: NaiveDate,
    candidates: impl IntoIterator<Item = i64>,
) -> Result<Vec<Planned>, String> {
    let date = date.to_string();
    let folder = folder.to_str().ok_or("keeper project path is not UTF-8")?;
    atomic(db, |tx| {
        if tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM keeper_passes WHERE project_id=?1 AND pass_date>?2)",
                params![project, date],
                |r| r.get::<_, bool>(0),
            )
            .map_err(display)?
        {
            return Ok(Vec::new());
        }
        tx.execute(
            "INSERT OR IGNORE INTO keeper_passes(run_id,project_id,pass_date,project_folder) VALUES (?1,?2,?3,?4)",
            params![run, project, date, folder],
        ).map_err(display)?;
        let status: String = tx.query_row(
            "SELECT status FROM keeper_passes WHERE run_id=?1 AND project_id=?2 AND pass_date=?3 AND project_folder=?4",
            params![run, project, date, folder], |row| row.get(0),
        ).map_err(display)?;
        if status != "open" {
            return Ok(Vec::new());
        }
        let consumed: i64 = tx
            .query_row(
                "SELECT COALESCE((SELECT charged_count FROM keeper_daily_slot_counts
                              WHERE project_id=?1 AND pass_date=?2),0) + COUNT(*)
               FROM keeper_session_memories m JOIN keeper_sessions s USING(run_id,session_index)
               JOIN keeper_passes p USING(run_id)
              WHERE p.project_id=?1 AND p.pass_date=?2 AND s.status='planned' AND m.reserved=1",
                params![project, date],
                |row| row.get(0),
            )
            .map_err(display)?;
        let available = DAILY_LIMIT.saturating_sub(consumed as usize);
        let mut excluded = tx.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM keeper_session_memories m
                           JOIN keeper_sessions s USING(run_id,session_index) JOIN keeper_passes p USING(run_id)
                          WHERE p.project_id=?1 AND m.memory_id=?3 AND s.status IN ('planned','started')
                            AND (m.reserved=1 OR m.shown=1))
                    OR EXISTS(SELECT 1 FROM keeper_daily_slots WHERE project_id=?1 AND pass_date=?2 AND memory_id=?3)
                    OR EXISTS(SELECT 1 FROM keeper_memory_state k JOIN memories m ON m.id=k.memory_id
                               WHERE k.project_id=?1 AND k.memory_id=?3 AND k.too_large_revision=m.revision AND k.next_look_date>?2)"
        ).map_err(display)?;
        let mut ids = Vec::new();
        let mut distinct = std::collections::HashSet::new();
        for id in candidates {
            if ids.len() == available {
                break;
            }
            if distinct.insert(id)
                && !excluded
                    .query_row(params![project, date, id], |r| r.get::<_, bool>(0))
                    .map_err(display)?
            {
                ids.push(id);
            }
        }
        let mut planned = Vec::new();
        let cohorts = ids.len().div_ceil(COHORT_LIMIT);
        let mut remaining = ids.as_slice();
        for count in (1..=cohorts).rev() {
            let (cohort, rest) = remaining.split_at(remaining.len().div_ceil(count));
            planned.push(add_plan(tx, run, cohort)?);
            remaining = rest;
        }
        // A newer pass must not select from a still-reserved older cohort,
        // even when starting the newer pass is what closes that cohort.
        tx.execute(
            "UPDATE keeper_sessions SET status='closed' WHERE status='planned' AND run_id IN
               (SELECT run_id FROM keeper_passes WHERE project_id=?1 AND pass_date<?2)",
            params![project, date],
        )
        .map_err(display)?;
        tx.execute(
            "UPDATE keeper_session_memories AS m SET reserved=0 WHERE reserved=1 AND EXISTS
            (SELECT 1 FROM keeper_sessions s JOIN keeper_passes p USING(run_id)
             WHERE p.project_id=?1 AND p.pass_date<?2 AND s.status='closed'
               AND m.run_id=s.run_id AND m.session_index=s.session_index)",
            params![project, date],
        )
        .map_err(display)?;
        Ok(planned)
    })
}

pub(super) fn add_plan(tx: &Transaction<'_>, run: &str, ids: &[i64]) -> Result<Planned, String> {
    let index: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(session_index)+1,0) FROM keeper_sessions WHERE run_id=?1",
            [run],
            |row| row.get(0),
        )
        .map_err(display)?;
    let key = Key {
        run: run.into(),
        index,
    };
    tx.execute(
        "INSERT INTO keeper_sessions(run_id,session_index) VALUES (?1,?2)",
        params![run, index],
    )
    .map_err(display)?;
    insert_plan_rows(tx, &key, ids)?;
    Ok(Planned {
        key,
        ids: ids.to_vec(),
    })
}

fn insert_plan_rows(tx: &Transaction<'_>, key: &Key, ids: &[i64]) -> Result<(), String> {
    let mut insert = tx
        .prepare_cached(
            "INSERT INTO keeper_session_memories(run_id,session_index,memory_id,position,reserved)
         VALUES (?1,?2,?3,?4,1)",
        )
        .map_err(display)?;
    for (position, id) in ids.iter().enumerate() {
        insert
            .execute(params![key.run, key.index, id, position as i64])
            .map_err(display)?;
    }
    Ok(())
}

fn members(conn: &Connection, key: &Key) -> Result<Vec<i64>, String> {
    let mut rows = conn
        .prepare_cached(
            "SELECT memory_id FROM keeper_session_memories WHERE run_id=?1 AND session_index=?2
           AND reserved=1 ORDER BY position",
        )
        .map_err(display)?;
    let ids = rows
        .query_map(params![key.run, key.index], |r| r.get(0))
        .map_err(display)?;
    ids.collect::<rusqlite::Result<_>>().map_err(display)
}

pub(crate) fn planned(db: &ContextDb, run: &str) -> Result<Vec<Planned>, String> {
    db.with_connection(|conn| {
        let mut rows = conn.prepare_cached(
            "SELECT session_index FROM keeper_sessions WHERE run_id=?1 AND status='planned' ORDER BY session_index",
        ).map_err(display)?;
        let indexes = rows.query_map([run], |r| r.get(0)).map_err(display)?;
        indexes.map(|index| {
            let key = Key { run: run.into(), index: index.map_err(display)? };
            Ok(Planned { ids: members(conn, &key)?, key })
        }).collect()
    })
}

pub fn recover_started(db: &ContextDb) -> Result<Vec<Recovery>, String> {
    db.with_connection(|conn| {
        let mut rows = conn
            .prepare_cached(
                "SELECT run_id,session_index,project_id FROM keeper_sessions
               JOIN keeper_passes USING(run_id) WHERE keeper_sessions.status='started'
               ORDER BY pass_date,run_id,session_index",
            )
            .map_err(display)?;
        let sessions = rows
            .query_map([], |r| {
                Ok(Recovery {
                    key: Key {
                        run: r.get(0)?,
                        index: r.get(1)?,
                    },
                    project: r.get(2)?,
                })
            })
            .map_err(display)?;
        sessions.collect::<rusqlite::Result<_>>().map_err(display)
    })
}

#[derive(Clone)]
pub(crate) struct SessionOptions {
    pub(crate) spend_work: Option<crate::summary::account_wait::WorkKey>,
    pub(crate) profile: Arc<Profile>,
    pub(crate) task_id: String,
    pub(crate) workspace_rules: Option<String>,
    pub(crate) embedding: Option<Provider>,
    pub(crate) authorize: Option<crate::client::DispatchCheck>,
    pub(crate) deletion_fence: Option<mc_db::side_chats::Fence>,
}

/// A started record must go through the finalizer regardless of the run
/// result. A closed record charged nothing and has no verdicts to apply.
pub(crate) struct SessionEnd {
    pub(crate) started: bool,
    pub(crate) result: Option<Result<TaskReply, TaskError>>,
}

pub(crate) async fn run_session<C: RunnerClient + Router>(
    client: &C,
    db: Arc<ContextDb>,
    pass: Arc<Pass>,
    key: Key,
    reader: &crate::dreamer::plan::Reader,
    options: SessionOptions,
) -> Result<SessionEnd, String> {
    run_session_with(client, db, pass, key, reader, options, None).await
}

pub(super) async fn run_session_with<C: RunnerClient + Router>(
    client: &C,
    db: Arc<ContextDb>,
    pass: Arc<Pass>,
    key: Key,
    reader: &crate::dreamer::plan::Reader,
    options: SessionOptions,
    bench: Option<Arc<BenchSettings>>,
) -> Result<SessionEnd, String> {
    if pass.lines.shown.is_empty() {
        close_plan(&db, &key)?;
        return Ok(SessionEnd {
            started: false,
            result: None,
        });
    }
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let deadline_ms = crate::memory_writes::now_ms() + DEADLINE.as_millis() as i64;
    let project_root = bench
        .as_ref()
        .map_or_else(|| pass.mirror.root(), |_| pass.folder.as_path())
        .to_str()
        .ok_or("keeper mirror path is not UTF-8")?
        .to_owned();
    let session = Session {
        db,
        pass,
        key,
        options,
        bench,
        deadline,
        deadline_ms,
    };
    let run_name = session
        .db
        .with_connection(|conn| crate::dreamer::store::runner_name(conn, &session.key.run))
        .map_err(display)?;
    let wire_run = format!("keeper-{run_name}-{}", session.key.index);
    let purpose = crate::attribution::Purpose::dream(KIND, Some(&session.pass.project));
    let job = TaskRun {
        demand: routing::DREAM_DEMANDS
            .iter()
            .find(|demand| demand.kind == KIND)
            .expect("keeper demand"),
        run_id: &wire_run,
        project_root: &project_root,
        reader: Some(reader),
        remaining_tokens: u64::MAX,
        attribution: Some(crate::attribution::Attribution {
            db: &session.db,
            purpose: &purpose,
            deletion_fence: session.options.deletion_fence.as_ref(),
        }),
    };
    let fence = session
        .options
        .authorize
        .clone()
        .map(crate::summary::run::SendFence::new);
    let work = session
        .options
        .spend_work
        .clone()
        .map(|key| (session.db.as_ref(), key));
    let result = run::run_keeper(client, &job, &session, fence, work).await;
    let started = session.started()?;
    if !started {
        close_plan(&session.db, &session.key)?;
    }
    Ok(SessionEnd {
        started,
        result: Some(result),
    })
}

pub(super) fn close_plan(db: &ContextDb, key: &Key) -> Result<(), String> {
    atomic(db, |tx| {
        tx.execute("UPDATE keeper_sessions SET status='closed' WHERE run_id=?1 AND session_index=?2 AND status='planned'", params![key.run,key.index]).map_err(display)?;
        release_rows(tx, key)
    })
}

fn release_rows(tx: &Transaction<'_>, key: &Key) -> Result<(), String> {
    tx.execute("UPDATE keeper_session_memories SET reserved=0 WHERE run_id=?1 AND session_index=?2 AND reserved=1", params![key.run,key.index]).map_err(display)?;
    Ok(())
}

pub(crate) struct Session {
    pub(super) db: Arc<ContextDb>,
    pub(super) pass: Arc<Pass>,
    pub key: Key,
    options: SessionOptions,
    pub(super) bench: Option<Arc<BenchSettings>>,
    pub(crate) deadline: tokio::time::Instant,
    deadline_ms: i64,
}

pub(crate) struct Prepared {
    pub(crate) system: String,
    pub(crate) prompt: String,
    pub(crate) plan: PlanRun,
    pub(crate) attempt: Arc<Attempt>,
    shown: BTreeMap<i64, i64>,
    missing: usize,
}

impl Session {
    pub(super) fn pack_digest(&self) -> &str {
        &self.options.profile.digest
    }

    pub(super) fn memory_reader(&self) -> crate::memory_profile::visibility::Reader {
        crate::memory_profile::visibility::Reader::for_profile(&self.options.profile)
    }

    pub(super) fn authority(&self) -> Option<crate::client::DispatchCheck> {
        self.options.authorize.clone()
    }

    pub(crate) fn is_bench(&self) -> bool {
        self.bench.is_some()
    }

    pub(super) fn embedding(&self) -> Option<Provider> {
        if self.is_bench() {
            None
        } else {
            self.options.embedding.clone()
        }
    }

    fn started(&self) -> Result<bool, String> {
        self.db.with_connection(|conn| {
            conn.query_row(
                "SELECT s.status='started' FROM keeper_sessions s JOIN keeper_passes p USING(run_id)
                 WHERE run_id=?1 AND session_index=?2 AND p.project_id=?3 AND p.project_folder=?4",
                params![self.key.run, self.key.index,self.pass.project,self.pass.folder.to_str().ok_or("keeper project path is not UTF-8")?],
                |r| r.get(0),
            )
            .map_err(display)
        })
    }

    /// A long read of a project's memories and chats, in one read transaction
    /// on a connection of its own. Every chat waits for the shared one.
    fn read<T>(&self, read: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
        self.db
            .with_keeper_search_reader_until(self.deadline.into_std(), |conn, _| read(conn))
            .ok_or("no read connection was free before the keeper session's deadline")?
    }

    pub(crate) async fn prepare<C: RunnerClient>(
        &self,
        client: &C,
        child: &Child,
        reader: &crate::dreamer::plan::Reader,
        route: Value,
        window: Window,
        output: u64,
    ) -> Result<Option<Prepared>, String> {
        let started = self.started()?;
        if self.bench.is_none() {
            backfill(
                &self.db,
                &self.pass.project,
                &self.memory_reader(),
                self.options.embedding.as_ref(),
                self.deadline,
            )
            .await?;
        }
        let handoff = tools::reader_handoff(client, child, reader, self.deadline).await?;
        let history = self.read(|conn| match &self.bench {
            Some(bench) => bench.history(conn, &self.pass.project),
            None => History::for_keeper(conn, &self.pass.project),
        })?;
        let names = self
            .pass
            .lines
            .shown
            .iter()
            .map(|line| line.name.as_str())
            .collect();
        let definitions = lab::keeper_tools(names, &history.scope)?;
        let context = context(self.pass.as_ref(), self.options.workspace_rules.as_deref());
        let categories = super::gate::categories(&self.options.profile);
        loop {
            let (mut ids, carried) = self.input(started)?;
            if ids.is_empty() {
                return Ok(None);
            }
            let mut context = context.clone();
            facts::append_context(&mut context, &carried);
            let proposed = ids.len();
            let Blocks {
                memories,
                shown,
                missing,
                ..
            } = self.read(|snapshot| {
                // Read blocks and the revisions they show from the same
                // snapshot, including the neighbours that can be survivors.
                // A planned row can turn protected, inactive or proposed while
                // its cohort waits; production drops it here before it is
                // shown. Bench cohorts are fixed and read a frozen store.
                if !started && !self.is_bench() {
                    let eligible = super::select::eligible_ids(
                        snapshot,
                        &self.pass.project,
                        crate::memory_writes::now_ms(),
                        &ids,
                        &categories,
                        &self.memory_reader(),
                    )?;
                    ids.retain(|id| eligible.contains(id));
                }
                blocks(
                    snapshot,
                    &self.pass.project,
                    &self.options,
                    self.bench.as_deref(),
                    &history,
                    &mut ids,
                )
            })?;
            if self.is_bench() && ids.len() != proposed {
                return Err(
                    "the frozen store does not contain every eligible cohort memory".into(),
                );
            }
            if ids.is_empty() {
                return Ok(None);
            }
            let (system, mut prompt) = render(
                &self.options,
                &self.pass,
                &handoff.guidance,
                &context,
                &memories.text,
            )?;
            if let Some(legend) = history.scope.legend() {
                prompt.push_str("\n\n");
                prompt.push_str(&legend);
            }
            if window.admits(output, &system, &prompt) {
                let plan = handoff.plan(&system, &definitions)?;
                let attempt = Arc::new(Attempt::new(
                    self,
                    child.clone(),
                    route,
                    definitions,
                    history,
                    memories,
                    ids,
                ));
                return Ok(Some(Prepared {
                    system,
                    prompt,
                    plan,
                    attempt,
                    shown,
                    missing,
                }));
            }
            if started {
                return Err(
                    "the keeper's remaining request does not fit the fallback model".into(),
                );
            }
            if self.is_bench() {
                return Err("the frozen cohort does not fit the pinned model".into());
            }
            if self.halve(&shown)? {
                continue;
            }
            return Ok(None);
        }
    }

    fn input(&self, started: bool) -> Result<(Vec<i64>, Vec<facts::Fact>), String> {
        let (ids, facts, discarded) = atomic(&self.db, |conn| {
            let ids = if started {
                let mut statement = conn.prepare_cached("SELECT m.memory_id FROM keeper_session_memories m
                    WHERE m.run_id=?1 AND m.session_index=?2 AND m.shown=1 AND NOT EXISTS
                      (SELECT 1 FROM keeper_verdicts v WHERE v.run_id=m.run_id AND v.session_index=m.session_index AND v.memory_id=m.memory_id)
                    ORDER BY m.position").map_err(display)?;
                let rows = statement
                    .query_map(params![self.key.run, self.key.index], |row| row.get(0))
                    .map_err(display)?;
                rows.collect::<rusqlite::Result<_>>().map_err(display)?
            } else {
                members(conn, &self.key)?
            };
            let (facts, discarded) = carried::load(conn, &self.key.run, self.pack_digest())?;
            Ok((ids, facts, discarded))
        })?;
        if let Some(discarded) = discarded {
            tracing::info!(target: "mc_module::dreamer::tasks::keeper::session", run = %self.key.run, discarded, "ck-mc: keeper: discarded carried facts without the current memory pack");
        }
        Ok((ids, facts))
    }

    fn halve(&self, shown: &BTreeMap<i64, i64>) -> Result<bool, String> {
        atomic(&self.db, |tx| {
            let ids = members(tx, &self.key)?;
            if ids.len() <= 1 {
                if let Some((id, revision)) = ids
                    .first()
                    .and_then(|id| shown.get(id).map(|rev| (*id, *rev)))
                {
                    defer_large(tx, &self.key, id, revision)?;
                }
                tx.execute("UPDATE keeper_sessions SET status='closed' WHERE run_id=?1 AND session_index=?2 AND status='planned'",params![self.key.run,self.key.index]).map_err(display)?;
                release_rows(tx, &self.key)?;
                return Ok(false);
            }
            let (first, second) = ids.split_at(ids.len().div_ceil(2));
            tx.execute("DELETE FROM keeper_session_memories WHERE run_id=?1 AND session_index=?2 AND reserved=1", params![self.key.run,self.key.index]).map_err(display)?;
            insert_plan_rows(tx, &self.key, first)?;
            add_plan(tx, &self.key.run, second)?;
            Ok(true)
        })
    }

    /// Record shown rows before dispatch; a crash with a possible send must
    /// recover from this record, never hand those slots to a second child.
    pub(crate) fn show(&self, prepared: &Prepared) -> Result<bool, String> {
        atomic(&self.db, |tx| {
            let first = tx.execute("UPDATE keeper_sessions SET status='started',deadline_at_ms=?3,shown_lines_json=?4,missing_vector_count=?5
               WHERE run_id=?1 AND session_index=?2 AND status='planned' AND EXISTS
                   (SELECT 1 FROM keeper_passes p WHERE p.run_id=?1 AND p.status='open' AND NOT EXISTS
                     (SELECT 1 FROM keeper_sessions s JOIN keeper_passes q USING(run_id) WHERE q.project_id=p.project_id AND s.status='started'))",
                 params![self.key.run,self.key.index,self.deadline_ms,json!(self.pass.lines.shown).to_string(),prepared.missing as i64]).map_err(display)? == 1;
            if !first && !tx.query_row("SELECT status='started' FROM keeper_sessions WHERE run_id=?1 AND session_index=?2",params![self.key.run,self.key.index], |r| r.get::<_, bool>(0)).map_err(display)? {
                return Err("the planned keeper session is no longer available".into());
            }
            for (&id, &revision) in &prepared.shown {
                record_revision(tx, &self.key, id, revision)?;
            }
            if first {
                for id in &prepared.attempt.ids {
                    tx.execute("UPDATE keeper_session_memories SET reserved=0,shown=1 WHERE run_id=?1 AND session_index=?2 AND memory_id=?3",params![self.key.run,self.key.index,id]).map_err(display)?;
                    tx.execute(
                        "INSERT OR IGNORE INTO keeper_daily_slots(project_id,pass_date,memory_id)
                        SELECT project_id,pass_date,?2 FROM keeper_passes WHERE run_id=?1",
                        params![self.key.run, id],
                    )
                    .map_err(display)?;
                }
                release_rows(tx, &self.key)?;
            }
            Ok(first)
        })
    }

    /// A refusal known to precede every model step can relinquish its slots.
    /// An accepted send with unknown usage stays charged for recovery.
    pub(crate) fn never_ran(&self) -> Result<(), String> {
        atomic(&self.db, |tx| {
            let changed = tx.execute("UPDATE keeper_sessions SET status='closed' WHERE run_id=?1 AND session_index=?2 AND status='started'
                AND NOT EXISTS (SELECT 1 FROM keeper_verdicts WHERE run_id=?1 AND session_index=?2)
                AND facts_json='[]'",params![self.key.run,self.key.index]).map_err(display)?;
            if changed == 1 {
                let released = tx.execute("DELETE FROM keeper_daily_slots AS d WHERE EXISTS (SELECT 1 FROM keeper_passes p WHERE p.run_id=?1
                     AND p.project_id=d.project_id AND p.pass_date=d.pass_date) AND d.memory_id IN
                       (SELECT memory_id FROM keeper_session_memories WHERE run_id=?1 AND session_index=?2 AND shown=1)",params![self.key.run,self.key.index]).map_err(display)? as i64;
                // Hard deletion removes the memory's slot row without refunding
                // it. Subtract only the rows actually released by this refusal.
                if released > 0 {
                    tx.execute("DELETE FROM keeper_daily_slot_counts AS d WHERE charged_count=?2 AND EXISTS
                         (SELECT 1 FROM keeper_passes p WHERE p.run_id=?1 AND p.project_id=d.project_id AND p.pass_date=d.pass_date)",params![self.key.run,released]).map_err(display)?;
                    tx.execute("UPDATE keeper_daily_slot_counts AS d SET charged_count=charged_count-?2 WHERE EXISTS
                         (SELECT 1 FROM keeper_passes p WHERE p.run_id=?1 AND p.project_id=d.project_id AND p.pass_date=d.pass_date)",params![self.key.run,released]).map_err(display)?;
                }
                tx.execute("UPDATE keeper_session_memories SET shown=0 WHERE run_id=?1 AND session_index=?2",params![self.key.run,self.key.index]).map_err(display)?;
            }
            Ok(())
        })
    }
}

pub(super) fn record_revision(
    tx: &Transaction<'_>,
    key: &Key,
    id: i64,
    revision: i64,
) -> Result<(), String> {
    tx.execute("INSERT INTO keeper_session_memories(run_id,session_index,memory_id,revision) VALUES (?1,?2,?3,?4)
       ON CONFLICT(run_id,session_index,memory_id) DO UPDATE SET
         conflicting=CASE WHEN revision IS NOT NULL AND revision<>excluded.revision THEN 1 ELSE conflicting END,
         revision=COALESCE(revision,excluded.revision)", params![key.run,key.index,id,revision]).map_err(display)?;
    Ok(())
}

fn defer_large(tx: &Transaction<'_>, key: &Key, id: i64, revision: i64) -> Result<(), String> {
    let written = tx.execute("INSERT INTO keeper_memory_state(memory_id,project_id,next_look_date,interval_days,too_large_revision)
        SELECT m.id,p.project_id,date(p.pass_date,'+14 days'),14,m.revision FROM keeper_passes p JOIN memories m ON m.id=?2 AND m.revision=?3 WHERE p.run_id=?1
        ON CONFLICT(memory_id) DO UPDATE SET next_look_date=excluded.next_look_date, too_large_revision=excluded.too_large_revision",
        params![key.run,id,revision]).map_err(display)?;
    if written == 0 {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json)
        SELECT project_id,pass_date,'undecided',?2 FROM keeper_passes WHERE run_id=?1",
        params![
            key.run,
            json!({"id":id,"reason":"too large to judge"}).to_string()
        ],
    )
    .map_err(display)?;
    tx.execute(
        "INSERT INTO keeper_list_item_memories(item_id,memory_id) VALUES (last_insert_rowid(),?1)",
        [id],
    )
    .map_err(display)?;
    Ok(())
}

struct Candidate {
    text: frozen::RelatedMemory,
    session: Option<String>,
    revision: i64,
    vector: Option<Vec<f32>>,
}

const CANDIDATES: &str =
    "FROM memories m LEFT JOIN memory_embeddings e ON e.memory_id=m.id AND e.model_id=?1
       WHERE m.level='project' AND m.owner_id=?2 AND m.status='active'
         AND mc_memory_visible(m.category,m.sensitive,?3)
         AND m.superseded_by_memory_id IS NULL AND (m.expires_at IS NULL OR m.expires_at>?4)";

fn candidates(
    conn: &Connection,
    project: &str,
    reader: &crate::memory_profile::visibility::Reader,
    model: Option<&str>,
    now: i64,
) -> Result<BTreeMap<i64, Candidate>, String> {
    let mut statement = conn.prepare_cached(&format!("SELECT m.id,m.category,m.content,m.created_at,m.source_session_id,m.revision,e.embedding {CANDIDATES}")).map_err(display)?;
    let rows = statement
        .query_map(params![model, project, reader.sql_arg(), now], |row| {
            let vector: Option<Vec<u8>> = row.get(6)?;
            Ok((
                row.get(0)?,
                Candidate {
                    text: frozen::RelatedMemory {
                        category: row.get(1)?,
                        content: row.get(2)?,
                        created: row.get(3)?,
                        workspace: false,
                    },
                    session: row.get(4)?,
                    revision: row.get(5)?,
                    vector: vector.as_deref().and_then(embedding::decode),
                },
            ))
        })
        .map_err(display)?;
    rows.collect::<rusqlite::Result<_>>().map_err(display)
}

async fn backfill(
    db: &ContextDb,
    project: &str,
    reader: &crate::memory_profile::visibility::Reader,
    provider: Option<&Provider>,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    let Some(provider) = provider else {
        return Ok(());
    };
    let model = provider.model_id();
    backfill_with(db, project, reader, &model, deadline, |texts| async move {
        provider.embed_documents(&texts).await
    })
    .await
}

async fn backfill_with<F: Future<Output = Option<Vec<Option<Vec<f32>>>>>>(
    db: &ContextDb,
    project: &str,
    reader: &crate::memory_profile::visibility::Reader,
    model: &str,
    deadline: tokio::time::Instant,
    embed: impl Fn(Vec<String>) -> F,
) -> Result<(), String> {
    let mut cursor = 0;
    loop {
        let rows = db.with_connection(|conn| {
            let mut statement = conn
                .prepare_cached(&format!(
                    "SELECT m.id,m.content,m.normalized_hash {CANDIDATES}
                AND e.memory_id IS NULL AND m.id>?5 ORDER BY m.id LIMIT 32"
                ))
                .map_err(display)?;
            let rows = statement
                .query_map(
                    params![
                        model,
                        project,
                        reader.sql_arg(),
                        crate::memory_writes::now_ms(),
                        cursor
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .map_err(display)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(display)
        })?;
        let Some(last) = rows.last() else {
            return Ok(());
        };
        cursor = last.0;
        let texts: Vec<_> = rows.iter().map(|row| row.1.clone()).collect();
        let Ok(Some(vectors)) = tokio::time::timeout_at(deadline, embed(texts)).await else {
            return Ok(());
        };
        db.with_connection(|conn| {
            let mut visible = Vec::new();
            let mut results = Vec::new();
            for (row, vector) in rows.into_iter().zip(vectors) {
                if gate::readable(conn, project, row.0, reader).map_err(display)? == Some(true) {
                    visible.push(row);
                    results.push(vector);
                }
            }
            crate::upkeep::save_memory_vectors(conn, Some(project), model, &visible, results)
                .map(drop)
                .map_err(display)
        })?;
    }
}

#[derive(Default)]
pub(super) struct Lists {
    pub(super) twins: BTreeMap<i64, Vec<i64>>,
    pub(super) related: BTreeMap<i64, Vec<i64>>,
}

pub(super) struct Blocks {
    pub(super) memories: frozen::Memories,
    pub(super) lists: Lists,
    shown: BTreeMap<i64, i64>,
    missing: usize,
}

pub(super) fn blocks(
    conn: &Connection,
    project: &str,
    options: &SessionOptions,
    bench: Option<&BenchSettings>,
    history: &History,
    ids: &mut Vec<i64>,
) -> Result<Blocks, String> {
    let active_model = options.embedding.as_ref().map(Provider::model_id);
    let model = bench.map_or(active_model.as_deref(), |bench| {
        Some(bench.embedding_model.as_str())
    });
    let now = bench.map_or_else(crate::memory_writes::now_ms, |bench| bench.as_of_ms);
    let reader = crate::memory_profile::visibility::Reader::for_profile(&options.profile);
    let rows = candidates(conn, project, &reader, model, now)?;
    ids.retain(|id| rows.contains_key(id));
    ids.sort_by_key(|id| (rows[id].text.created, *id));
    let lists = neighbours(ids, &rows);
    let shown = ids
        .iter()
        .chain(lists.twins.values().flatten())
        .chain(lists.related.values().flatten())
        .map(|&id| (id, rows[&id].revision))
        .collect();
    let missing = ids.iter().filter(|id| rows[id].vector.is_none()).count();
    let related = frozen::Related(rows.into_iter().map(|(id, row)| (id, row.text)).collect());
    let headers = headers(conn, ids)?;
    let memories = frozen::keeper_memories(
        conn,
        &history.scope,
        &related,
        frozen::KeeperBlocks {
            project,
            ids,
            related: &lists.related,
            twins: &lists.twins,
            headers: &headers,
        },
    )?;
    Ok(Blocks {
        memories,
        lists,
        shown,
        missing,
    })
}

fn neighbours(ids: &[i64], rows: &BTreeMap<i64, Candidate>) -> Lists {
    use crate::dreamer::tasks::refresh_primers::promote::cosine;
    let mut lists = Lists::default();
    for id in ids {
        let origin = &rows[id];
        let Some(vector) = &origin.vector else {
            continue;
        };
        let mut scored: Vec<_> = rows
            .iter()
            .filter(|(other, _)| *other != id)
            .filter_map(|(&other, candidate)| {
                let score = cosine(vector, candidate.vector.as_deref()?);
                (score >= 0.50).then_some((other, score))
            })
            .collect();
        scored.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
        let twins: Vec<i64> = scored
            .iter()
            .filter(|(other, _)| {
                let candidate = &rows[other];
                !candidate.text.workspace
                    && origin.session.is_some()
                    && origin.session == candidate.session
                    && origin.text.created.abs_diff(candidate.text.created) <= 2_000
            })
            .take(2)
            .map(|&(id, _)| id)
            .collect();
        let related = scored
            .iter()
            .filter(|(id, score)| *score >= 0.70 && !twins.contains(id))
            .take(2)
            .map(|&(id, _)| id)
            .collect();
        lists.twins.insert(*id, twins);
        lists.related.insert(*id, related);
    }
    lists
}

fn headers(conn: &Connection, ids: &[i64]) -> Result<BTreeMap<i64, String>, String> {
    let mut read = conn
        .prepare_cached(
            "SELECT metadata_json,
       (SELECT MAX(j.applied_at) FROM memory_history h JOIN memory_journal j USING(decision_key)
         WHERE h.memory_id=m.id AND j.operation='ctx_memory_restore') FROM memories m WHERE id=?1",
        )
        .map_err(display)?;
    ids.iter()
        .map(|id| {
            let (meta, restore): (Option<String>, Option<i64>) = read
                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(display)?;
            let mut text = String::new();
            if let Some(meta) = meta.and_then(|m| serde_json::from_str::<Value>(&m).ok()) {
                let until = &meta["until"];
                if let Some(condition) = until["condition"].as_str().filter(|c| {
                    !c.trim().is_empty() && c.chars().count() <= 200 && !c.contains(['\n', '\r'])
                }) {
                    if until
                        .get("date")
                        .is_none_or(|date| date.as_str().and_then(facts::date).is_some())
                    {
                        writeln!(text, "Until: {condition}").expect("writing a string");
                        if let Some(date) = until["date"].as_str() {
                            writeln!(text, "Until date: {date}").expect("writing a string");
                        }
                    }
                }
            }
            if let Some(date) = restore.and_then(chrono::DateTime::from_timestamp_millis) {
                writeln!(
                    text,
                    "Restored: {}, by the project's main agent",
                    date.date_naive()
                )
                .expect("writing a string");
            }
            Ok((*id, text))
        })
        .collect()
}

fn context(pass: &Pass, workspace: Option<&str>) -> String {
    let mut pieces = Vec::new();
    let mut default_architecture = String::new();
    if let Some(first) = pass.lines.shown.first().filter(|first| {
        pass.lines
            .live
            .first()
            .is_some_and(|live| first.name == live.name)
    }) {
        let root = pass.mirror.root().join(&first.name);
        if let Ok(architecture) = std::fs::read_to_string(root.join("ARCHITECTURE.md")) {
            pieces.push(format!("## Architecture\n\n{architecture}"));
            default_architecture = architecture;
        }
        if let Ok(structure) = std::fs::read_to_string(root.join("STRUCTURE.md")) {
            pieces.push(format!("## Structure\n\n{structure}"));
        }
    }
    let default_lines: BTreeSet<_> = default_architecture.lines().collect();
    for line in &pass.lines.shown {
        if pass
            .lines
            .live
            .first()
            .is_some_and(|live| line.name == live.name)
        {
            continue;
        }
        if let Ok(architecture) =
            std::fs::read_to_string(pass.mirror.root().join(&line.name).join("ARCHITECTURE.md"))
        {
            let difference = architecture
                .lines()
                .filter(|text| !default_lines.contains(text))
                .collect::<Vec<_>>()
                .join("\n");
            if !difference.trim().is_empty() {
                pieces.push(format!("## Architecture ({}/)\n\n{difference}", line.name));
            }
        }
    }
    if let Some(workspace) = workspace.filter(|text| !text.trim().is_empty()) {
        pieces.push(format!("## Workspace rules\n\n{workspace}"));
    }
    pieces.join("\n\n")
}

fn render(
    options: &SessionOptions,
    pass: &Pass,
    guidance: &str,
    context: &str,
    memories: &str,
) -> Result<(String, String), String> {
    let frame = "dreamer/keeper.input";
    let template = crate::memory_profile::FRAMES
        .iter()
        .find(|(name, _)| *name == frame)
        .expect("keeper input frame")
        .1;
    let (begin, rest) = template
        .split_once("⟦context⟧")
        .ok_or("keeper context slot is missing")?;
    let (middle, end) = rest
        .split_once("⟦memories⟧")
        .ok_or("keeper memories slot is missing")?;
    let input = format!("{begin}{context}{middle}{memories}{end}");
    let mut names: Vec<_> = pass
        .lines
        .shown
        .iter()
        .map(|line| format!("`{}/`", line.name))
        .collect();
    let names = match names.len() {
        0 => String::new(),
        1 => names.pop().unwrap(),
        _ => {
            let last = names.pop().unwrap();
            format!("{} and {last}", names.join(", "))
        }
    };
    task::task_prompts(
        &options.profile,
        KIND,
        &options.task_id,
        "user",
        &[(frame, &input)],
        &[
            ("projectIdentity", &pass.project),
            ("keeper.tools", guidance),
            ("keeper.lines", &names),
        ],
    )
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "session_tests.rs"]
pub mod tests;
