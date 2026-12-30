//! Run the scheduled keeper against a frozen corpus without finalizing anything.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cortexkit_role_llm_runner::service_tier::{parse_request, ServiceTier};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::lines::Line;
use super::session::{self, display, Pass, SessionOptions};
use crate::client::RunnerClient;
use crate::context_db::ContextDb;
use crate::dreamer::git_path::{canonicalize_for_git, git_compatible};
use crate::dreamer::{lab, plan};
use crate::routing::Router;
use crate::search::lab::History;

pub(crate) const ROUTE: &str = "openai/gpt-6.2-sol:xhigh";
const TIER: &str = "ultrafast";

pub(crate) fn tier() -> ServiceTier {
    parse_request(Some(&json!(TIER)))
        .expect("valid bench tier")
        .expect("explicit bench tier")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    keeper_bench: Spec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    project: String,
    workspace: Option<String>,
    root: PathBuf,
    store: PathBuf,
    commits: Commits,
    as_of_ms: i64,
    embedding_model: String,
    cohorts_file: PathBuf,
    history_sessions_file: PathBuf,
    excluded_paths_file: PathBuf,
    score_exclusions_file: PathBuf,
    expected_neighbours_file: Option<PathBuf>,
    verdict_file: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Commits {
    master: String,
    module: String,
}

pub(super) struct Settings {
    pub(super) embedding_model: String,
    pub(super) as_of_ms: i64,
    pub(super) excluded_paths: Vec<String>,
    history_sessions: Vec<String>,
}

impl Settings {
    pub(super) fn history(&self, conn: &Connection, project: &str) -> Result<History, String> {
        History::for_lab(conn, project, Some(&self.history_sessions), true)
    }
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Neighbours {
    twins: Vec<i64>,
    related: Vec<i64>,
}

pub struct Start {
    project: String,
    root: PathBuf,
    store: PathBuf,
    lines: Vec<Line>,
    settings: Arc<Settings>,
    cohorts: Vec<Vec<i64>>,
    score_exclusions: BTreeSet<i64>,
    expected_neighbours: Option<BTreeMap<i64, Neighbours>>,
    output: Output,
}

impl Start {
    pub(crate) async fn load(request: Request, live: &Path) -> Result<Self, String> {
        let spec = request.keeper_bench;
        if spec.project.trim().is_empty()
            || crate::memory_levels::is_reserved_project_key(&spec.project)
            || spec
                .workspace
                .as_deref()
                .is_some_and(|id| id.trim().is_empty())
            || spec.embedding_model.trim().is_empty()
            || spec.as_of_ms <= 0
        {
            return Err(
                "bench needs a project, a pinned embedding model and a positive as_of_ms".into(),
            );
        }
        let root = absolute_input(&spec.root, live)?;
        let store = absolute_input(&spec.store, live)?;
        if !store.is_file()
            || store.starts_with(&root)
            || live
                .canonicalize()
                .is_ok_and(|live| live.starts_with(&root))
        {
            return Err("the bench needs a frozen store outside the reader root".into());
        }
        if fs::read_dir(&root).map_err(display)?.any(|entry| {
            !entry.is_ok_and(|entry| entry.file_name() == "master" || entry.file_name() == "module")
        }) {
            return Err("the reader root must contain only master/ and module/".into());
        }
        let lines = [
            ("master", spec.commits.master),
            ("module", spec.commits.module),
        ]
        .into_iter()
        .map(|(name, commit)| {
            let worktree = root.join(name);
            let git_path = git_compatible(&worktree);
            if canonicalize_for_git(&worktree).as_deref().ok() != Some(git_path.as_ref())
                || !worktree.is_dir()
            {
                return Err(format!(
                    "{name} must be a real checkout directly under root"
                ));
            }
            Ok(Line {
                name: name.into(),
                worktree: git_path.into_owned(),
                commit,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
        let read = |path: &Path| -> Result<PathBuf, String> {
            let path = absolute_input(path, live)?;
            if path.starts_with(&root) {
                return Err("bench input lists must be outside the reader root".into());
            }
            Ok(path)
        };
        let cohorts: Vec<Vec<i64>> = lab::bench_json(&read(&spec.cohorts_file)?, live)?;
        let ids = cohort_ids(&cohorts)?;
        let score_exclusions: Vec<i64> =
            lab::bench_json(&read(&spec.score_exclusions_file)?, live)?;
        let scoring: BTreeSet<_> = score_exclusions.iter().copied().collect();
        if scoring.len() != score_exclusions.len() || !scoring.is_subset(&ids) || scoring == ids {
            return Err(
                "score exclusions must be distinct cohort ids and leave at least one scored id"
                    .into(),
            );
        }
        let settings = Arc::new(Settings {
            embedding_model: spec.embedding_model,
            as_of_ms: spec.as_of_ms,
            history_sessions: lab::bench_json(&read(&spec.history_sessions_file)?, live)?,
            excluded_paths: lab::bench_json(&read(&spec.excluded_paths_file)?, live)?,
        });
        let expected_neighbours: Option<BTreeMap<i64, Neighbours>> = spec
            .expected_neighbours_file
            .as_ref()
            .map(|path| lab::bench_json(&read(path)?, live))
            .transpose()?;
        if expected_neighbours
            .as_ref()
            .is_some_and(|expected| expected.keys().copied().collect::<BTreeSet<_>>() != ids)
        {
            return Err("the recorded neighbour lists must cover every cohort id".into());
        }
        check_lines(&lines, &settings.excluded_paths).await?;
        let output = Output::create(&spec.verdict_file, &root, live)?;
        Ok(Self {
            project: spec.project,
            root,
            store,
            lines,
            settings,
            cohorts,
            score_exclusions: scoring,
            expected_neighbours,
            output,
        })
    }

    pub fn out_dir(&self) -> &Path {
        self.output
            .verdicts
            .parent()
            .expect("bench output has a parent")
    }

    pub async fn execute<C: RunnerClient + Router>(self, client: &C) {
        let check_only = self.expected_neighbours.is_some();
        let mut report = json!({
            "mode": if check_only { "check_neighbours" } else { "run" },
            "project": self.project, "lines": self.lines,
            "route_pin": ROUTE, "service_tier_requested": TIER, "sidekick": false,
            "embedding_model": self.settings.embedding_model, "as_of_ms": self.settings.as_of_ms,
            "cohorts": self.cohorts, "score_exclusions": self.score_exclusions,
            "history_sessions": self.settings.history_sessions, "excluded_paths": self.settings.excluded_paths,
        });
        let result = self.execute_inner(client, &mut report).await;
        if let Err(error) = &result {
            report["error"] = json!(error);
        }
        report["status"] = json!(if result.is_ok() { "complete" } else { "failed" });
        if let Err(error) = self.output.finish(&report) {
            tracing::warn!(target: "mc_module::dreamer::tasks::keeper::bench", %error, "ck-mc: keeper bench could not write its final report");
        }
    }

    async fn execute_inner<C: RunnerClient + Router>(
        &self,
        client: &C,
        report: &mut Value,
    ) -> Result<(), String> {
        let scratch = tempfile::Builder::new()
            .prefix("ck-mc-keeper-")
            .tempdir_in(self.out_dir())
            .map_err(display)?;
        let copy = scratch.path().join("context.db");
        let store = self.store.clone();
        let db = Arc::new(
            tokio::task::spawn_blocking(move || vacuum_copy(&store, &copy))
                .await
                .map_err(display)??,
        );
        let options = SessionOptions {
            spend_work: None,
            profile: Arc::new(crate::memory_profile::bundled_swe().map_err(|error| error.detail)?),
            task_id: "swe:keeper".into(),
            workspace_rules: None,
            embedding: None,
            authorize: None,
            deletion_fence: None,
        };
        let reader = crate::memory_profile::visibility::Reader::for_profile(&options.profile);
        db.with_connection(|conn| {
            let present = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_embeddings e JOIN memories m ON m.id=e.memory_id
                        WHERE e.model_id=?1 AND m.level='project' AND m.owner_id=?2
                          AND mc_memory_visible(m.category,m.sensitive,?3))",
                 params![self.settings.embedding_model, self.project, reader.sql_arg()],
                |row| row.get::<_, bool>(0),
            ).map_err(display)?;
            if !present {
                return Err(
                    "the frozen store has no vectors for the pinned model in this scope".into(),
                );
            }
            Ok::<_, String>(())
        })?;
        if let Some(expected) = &self.expected_neighbours {
            return self.check_neighbours(&db, &options, expected, report);
        }
        let run = scratch
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("bench scratch path is not UTF-8")?;
        let result = self
            .run_pass(client, &db, &options, run, scratch.path(), report)
            .await;
        let verdicts = verdict_map(&db, run)?;
        report["missing_ids"] = json!(self
            .cohorts
            .iter()
            .flatten()
            .filter(|id| !verdicts.contains_key(id))
            .collect::<Vec<_>>());
        report["verdict_count"] = json!(verdicts.len());
        write_new(&self.output.verdicts, &verdicts)?;
        let (slots, receipts) = db.with_connection(|conn| conn.query_row(
            "SELECT (SELECT COUNT(*) FROM keeper_daily_slots), (SELECT COUNT(*) FROM keeper_receipts)",
            [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )).map_err(display)?;
        report["slot_count"] = json!(slots);
        report["receipt_count"] = json!(receipts);
        if receipts != 0 {
            return Err("a keeper bench pass must not apply any verdicts".into());
        }
        result?;
        check_lines(&self.lines, &self.settings.excluded_paths).await?;
        if verdicts.len() != self.cohorts.iter().map(Vec::len).sum::<usize>() {
            return Err("the keeper bench pass is incomplete".into());
        }
        Ok(())
    }

    fn check_neighbours(
        &self,
        db: &ContextDb,
        options: &SessionOptions,
        expected: &BTreeMap<i64, Neighbours>,
        report: &mut Value,
    ) -> Result<(), String> {
        let mut actual = BTreeMap::new();
        let mut rendered = Vec::new();
        db.with_connection(|conn| {
            let history = self.settings.history(conn, &self.project)?;
            report["history_session_map"] = json!(history.scope.report());
            for ids in &self.cohorts {
                let mut ids = ids.clone();
                let mut blocks = session::blocks(
                    conn,
                    &self.project,
                    options,
                    Some(&self.settings),
                    &history,
                    &mut ids,
                )?;
                for id in ids {
                    actual.insert(
                        id,
                        Neighbours {
                            twins: blocks.lists.twins.remove(&id).unwrap_or_default(),
                            related: blocks.lists.related.remove(&id).unwrap_or_default(),
                        },
                    );
                }
                rendered.push(blocks.memories.text);
            }
            Ok::<_, String>(())
        })?;
        let mismatches: Vec<_> = expected
            .iter()
            .filter(|(id, lists)| actual.get(id) != Some(lists))
            .map(|(id, _)| id)
            .collect();
        report["neighbour_mismatch_ids"] = json!(mismatches);
        write_new(
            &self.out_dir().join("neighbours.json"),
            &json!({"lists": actual, "rendered_memory_blocks": rendered}),
        )?;
        if !mismatches.is_empty() {
            return Err("the bench neighbour lists differ from the recorded lists".into());
        }
        Ok(())
    }

    async fn run_pass<C: RunnerClient + Router>(
        &self,
        client: &C,
        db: &Arc<ContextDb>,
        options: &SessionOptions,
        run: &str,
        scratch: &Path,
        report: &mut Value,
    ) -> Result<(), String> {
        check_lines(&self.lines, &self.settings.excluded_paths).await?;
        let pass = Arc::new(
            Pass::bench(
                self.project.clone(),
                self.root.clone(),
                self.lines.clone(),
                scratch.to_owned(),
            )
            .await?,
        );
        let root = self.root.to_str().ok_or("bench reader root is not UTF-8")?;
        let reader = plan::select_reader(client, root).await?;
        let date = chrono::DateTime::from_timestamp_millis(self.settings.as_of_ms)
            .ok_or("bench as_of_ms is outside the calendar")?
            .date_naive()
            .to_string();
        let planned = session::atomic(db, |tx| {
            let fresh = tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM keeper_passes)
                AND NOT EXISTS(SELECT 1 FROM keeper_daily_slots) AND NOT EXISTS(SELECT 1 FROM keeper_receipts)", [], |row| row.get::<_, bool>(0)).map_err(display)?;
            if !fresh {
                return Err(
                    "the frozen bench store already contains keeper passes, slots or receipts"
                        .into(),
                );
            }
            tx.execute("INSERT INTO keeper_passes (run_id,project_id,pass_date,project_folder) VALUES (?1,?2,?3,?4)",
                params![run, self.project, date, root]).map_err(display)?;
            self.cohorts
                .iter()
                .map(|ids| session::add_plan(tx, run, ids))
                .collect::<Result<Vec<_>, _>>()
        })?;
        report["run_id"] = json!(run);
        report["sessions"] = json!([]);
        for planned in planned {
            let key = planned.key;
            let end = session::run_session_with(
                client,
                db.clone(),
                pass.clone(),
                key.clone(),
                &reader,
                options.clone(),
                Some(self.settings.clone()),
            )
            .await?;
            let state = db.with_connection(|conn| {
                conn.query_row("SELECT missing_vector_count,
                    (SELECT COUNT(*) FROM keeper_verdicts v WHERE v.run_id=s.run_id AND v.session_index=s.session_index)
                    FROM keeper_sessions s WHERE run_id=?1 AND session_index=?2",
                    params![key.run, key.index], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))).map_err(display)
            })?;
            let outcome = end.result.ok_or("the keeper bench session did not run")?;
            let mut session = json!({"cohort": key.index + 1, "missing_vectors": state.0, "verdict_count": state.1});
            match &outcome {
                Ok(reply) => {
                    session["child"] = json!(reply.child);
                    session["steps"] = json!(reply.steps);
                }
                Err(error) => session["error"] = json!(error.to_string()),
            }
            report["sessions"]
                .as_array_mut()
                .expect("bench session reports")
                .push(session);
            outcome.map_err(display)?;
            if !end.started || state.1 != planned.ids.len() as i64 {
                return Err(format!("bench cohort {} is incomplete", key.index + 1));
            }
            // End admission for this cohort, but retain its facts and raw submissions
            // for the next cohort and the output writer. Never call the finalizer.
            db.with_connection(|conn| {
                conn.execute(
                    "UPDATE keeper_sessions SET status='closed'
                WHERE run_id=?1 AND session_index=?2 AND status='started'",
                    params![key.run, key.index],
                )
            })
            .map_err(display)?;
        }
        Ok(())
    }
}

fn absolute_input(path: &Path, live: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("bench path must be absolute: {}", path.display()));
    }
    lab::bench_input(path, live)
}

fn cohort_ids(cohorts: &[Vec<i64>]) -> Result<BTreeSet<i64>, String> {
    if cohorts.len() != 4 || cohorts.iter().any(|ids| ids.is_empty() || ids.len() > 60) {
        return Err("a bench pass needs four cohorts of 1 to 60 ids each".into());
    }
    let mut ids = BTreeSet::new();
    if cohorts
        .iter()
        .flatten()
        .any(|id| *id <= 0 || !ids.insert(*id))
    {
        return Err("the four cohorts must contain distinct positive ids".into());
    }
    Ok(ids)
}

async fn check_lines(lines: &[Line], excluded: &[String]) -> Result<(), String> {
    for line in lines {
        lab::git::check_pin(&line.worktree, &line.commit, excluded).await?;
    }
    Ok(())
}

fn vacuum_copy(source: &Path, copy: &Path) -> Result<ContextDb, String> {
    let path = source.to_str().ok_or("bench store path must be UTF-8")?;
    for suffix in ["-wal", "-journal"] {
        let sidecar = format!("{path}{suffix}");
        match fs::symlink_metadata(&sidecar) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "bench store must be a standalone backup without {sidecar}"
                ))
            }
        }
    }
    let uri = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let source = Connection::open_with_flags(
        format!("file:{uri}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(display)?;
    source
        .execute(
            "VACUUM INTO ?1",
            [copy.to_str().ok_or("bench scratch path must be UTF-8")?],
        )
        .map_err(display)?;
    ContextDb::open(copy)
}

fn verdict_map(db: &ContextDb, run: &str) -> Result<BTreeMap<i64, Value>, String> {
    db.with_connection(|conn| {
        let mut query = conn
            .prepare("SELECT memory_id, verdict_json FROM keeper_verdicts WHERE run_id=?1")
            .map_err(display)?;
        let rows = query
            .query_map([run], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(display)?;
        rows.map(|row| {
            let (id, verdict) = row.map_err(display)?;
            Ok((id, serde_json::from_str(&verdict).map_err(display)?))
        })
        .collect()
    })
}

struct Output {
    verdicts: PathBuf,
    status: PathBuf,
    finished: AtomicBool,
}

impl Output {
    fn create(verdicts: &Path, reader_root: &Path, live: &Path) -> Result<Self, String> {
        if !verdicts.is_absolute()
            || verdicts
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err("verdict_file must be absolute and cannot contain ..".into());
        }
        let name = verdicts
            .file_name()
            .ok_or("verdict_file must name a file")?;
        if ["started.json", "run.json", "neighbours.json"]
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(std::ffi::OsStr::new(reserved)))
        {
            return Err("verdict_file uses a reserved bench report name".into());
        }
        let dir = verdicts
            .parent()
            .ok_or("verdict_file must be in a new directory")?;
        let grandparent = dir
            .parent()
            .ok_or("verdict_file must be in a new directory")?;
        let dir = grandparent.canonicalize().map_err(display)?.join(
            dir.file_name()
                .ok_or("verdict_file must be in a new directory")?,
        );
        if dir.starts_with(reader_root)
            || live
                .canonicalize()
                .ok()
                .and_then(|path| path.parent().map(Path::to_owned))
                .is_some_and(|parent| dir.starts_with(parent))
        {
            return Err(
                "bench output must be outside the reader root and live store directory".into(),
            );
        }
        fs::create_dir(&dir).map_err(|error| {
            format!(
                "bench needs a new output directory {}: {error}",
                dir.display()
            )
        })?;
        let output = Self {
            verdicts: dir.join(name),
            status: dir.join("run.json"),
            finished: AtomicBool::new(false),
        };
        write_new(
            &dir.join("started.json"),
            &json!({"pid":std::process::id(), "status_if_interrupted":"failed"}),
        )?;
        Ok(output)
    }

    fn finish(&self, report: &Value) -> Result<(), String> {
        write_new(&self.status, report)?;
        self.finished.store(true, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Relaxed) {
            let _ = self.finish(
                &json!({"status":"failed", "error":"the bench did not reach a final report"}),
            );
        }
    }
}

fn write_new(path: &Path, data: &impl Serialize) -> Result<(), String> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().expect("bench artifact has a parent"))
            .map_err(display)?;
    serde_json::to_writer_pretty(file.as_file_mut(), data).map_err(display)?;
    file.as_file().sync_all().map_err(display)?;
    file.persist_noclobber(path).map_err(display)?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "bench_tests.rs"]
pub mod tests;
