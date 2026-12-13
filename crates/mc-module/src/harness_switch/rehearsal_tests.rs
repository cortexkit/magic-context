//! Rehearse the app's move against the operator mover on independent copies.
//! Run from the repository root on macOS, with closed store copies under
//! this checkout's `target/scratch/`:
//!
//! ```sh
//! MC_SWITCH_CONTEXT_COPY=/absolute/checkout/target/scratch/context.db \
//! MC_SWITCH_SESSIONS_COPY=/absolute/checkout/target/scratch/sessions.db \
//! MC_SWITCH_PICK=3 MC_SWITCH_FTS=content nice -n 10 cargo test -p mc-module --lib --locked harness_switch_rehearse_on_store_copies -- --ignored --nocapture
//! ```
//!
//! Use `MC_SWITCH_CHATS='<harness>:<session id>,...'` instead of `PICK` to
//! name chats; set `MC_SWITCH_SEED`, `MC_SWITCH_TARGETS` (comma-separated),
//! or `MC_SWITCH_JOURNAL_COPY` to override the defaults.
//!
//! What a pass proves: for the stored rows of a real chat, at real store
//! size, the app's move service leaves both stores exactly as the operator's
//! mover does. What it does not prove: the message list a real runner would
//! send for that chat. The test builds that list itself from the store (one
//! new id per stored message), so a runner that folds, drops or adds
//! messages while it translates a transcript is covered only by the
//! recorded runner samples in the service's own tests.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::tests::settle_module;
use super::{list, result_bytes, run_answer, MoveParams, Outcome, MOVE_CHECK, MOVE_RUN};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::module::Module;
use crate::move_in::{move_in, MoveRequest};
use crate::move_renumber::HostMessage;
use crate::pass::Settings;
use crate::rehearsal_test_support::{scratch_root, sidecar_of, SIDECARS};
use crate::routing::{RouteError, Router};
use crate::store::Store;
use crate::summary::validate::ValidatedCompartment;

#[path = "rehearsal_compare.rs"]
mod compare;
#[path = "rehearsal_fixture.rs"]
mod fixture;
#[path = "rehearsal_fts.rs"]
pub(crate) mod fts;
#[path = "rehearsal_migration_115_tests.rs"]
mod migration_115;
#[path = "rehearsal_selection.rs"]
mod selection;
#[path = "rehearsal_startup.rs"]
mod startup;
#[path = "rehearsal_timing.rs"]
pub(crate) mod timing;

use compare::{Audit, Compared, Snapshot};
use fts::Level;
use selection::{Census, Chat, Name, Select};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const STEP_LIMIT: Duration = Duration::from_secs(900);
const AUDIT_LIMIT: Duration = Duration::from_secs(3600);
const WRAPUP_REQUIRED: &str = "summaries_do_not_reach_newest";

struct Pair {
    context: PathBuf,
    sessions: PathBuf,
    journal: Option<PathBuf>,
}

impl Pair {
    fn copy_to(&self, dir: &Path) -> Result<Self> {
        std::fs::create_dir(dir)?;
        let context = dir.join("context.db");
        let sessions = dir.join("sessions.db");
        for (from, to) in [(&self.context, &context), (&self.sessions, &sessions)] {
            copy_file(from, to)?;
            for suffix in SIDECARS {
                let sidecar = sidecar_of(from, suffix);
                if sidecar.try_exists()? {
                    // Copy a quiescent WAL or rollback journal with its DB.
                    // SHM is derived from the WAL and is rebuilt on our copy.
                    if *suffix != "-shm" {
                        copy_file(&sidecar, &sidecar_of(to, suffix))?;
                    }
                }
            }
        }
        let journal = if let Some(from) = &self.journal {
            let to = crate::agent_data::journal::path(&context);
            std::fs::create_dir(to.parent().expect("journal folder"))?;
            copy_file(from, &to)?;
            Some(to)
        } else {
            None
        };
        Ok(Self {
            context,
            sessions,
            journal,
        })
    }
}

#[cfg(not(target_os = "macos"))]
fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::copy(from, to).map(|_| ())
}

/// Keep copies on the same volume so the standard library can clone them
/// on APFS instead of copying gigabytes of unchanged store pages.
#[cfg(target_os = "macos")]
fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    if std::fs::metadata(from)?.dev()
        != std::fs::metadata(to.parent().expect("copy directory"))?.dev()
    {
        return Err(std::io::Error::other(
            "rehearsal input and working pair are on different volumes",
        ));
    }
    std::fs::copy(from, to).map(|_| ())
}

/// Keep the probe's output until the caller measures the volume's free
/// space; deleting it first would hide a full byte copy.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "measure a large working file on APFS; leaves the probe copy in scratch for df"]
fn harness_switch_verify_apfs_copy() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let scratch = operator_scratch()?;
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let source = crate::rehearsal_test_support::guarded_copy(
        &std::env::var("MC_SWITCH_CONTEXT_COPY")?,
        &scratch,
        &home,
    )?;
    let stat = std::fs::metadata(&source)?;
    if stat.len() < 128 * 1024 * 1024 {
        return Err("the APFS probe needs at least 128 MiB of input".into());
    }
    let directory = scratch.join("harness-switch-copy-probe");
    std::fs::create_dir(&directory)?;
    let target = directory.join("copy.db");
    let started = Instant::now();
    copy_file(&source, &target)?;
    let elapsed = started.elapsed();
    let copy = std::fs::metadata(&target)?;
    if copy.ino() == stat.ino() || copy.len() != stat.len() {
        return Err("the APFS probe did not make an independent equal-size file".into());
    }
    println!(
        "APFS copy probe: {} bytes in {:.3} ms at {}",
        stat.len(),
        millis(elapsed),
        target.display()
    );
    Ok(())
}

fn read_db(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn target_runner(harness: &str) -> Option<&'static str> {
    match harness {
        "runner" => Some("broca"),
        "opencode" | "opencode2" | "pi" | "claude-code" => Some("thalamus-harness"),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    None,
    ExtraOtherRow,
    ChangedMovedRow,
    StaleMemoryCitation,
    OmittedMessage,
    CorruptPosting,
    ChangeDocument,
    PruneFreshDecision,
    CheckFixtureEndpoints,
}

struct SyntheticMove {
    target: Name,
    body: Arc<[u8]>,
    params: Value,
}

impl SyntheticMove {
    fn target(chat: &Chat, harness: &str, index: usize) -> Name {
        Name::new(
            harness,
            &format!("mc-rehearsal-{}-{index}", chat.name.short()),
        )
    }

    fn new(
        chat: &Chat,
        coordinates: &[(u64, String)],
        harness: &str,
        index: usize,
        control: Control,
    ) -> Result<Self> {
        let runner = target_runner(harness).ok_or("unsupported target harness")?;
        let target = Self::target(chat, harness, index);
        let source = SessionRef::new(
            chat.runner.as_ref().map_err(|reason| *reason)?,
            &chat.name.harness,
            &chat.name.session,
        );
        let destination = SessionRef::new(runner, harness, &target.session);
        let mut messages: Vec<_> = coordinates
            .iter()
            .map(|(ordinal, mid)| HostMessage {
                mid: format!("{}-m{ordinal}", target.session),
                entry: Some(*ordinal),
                source_entry: Some(Some(*ordinal)),
                source_mid: Some(mid.clone()),
                merged_into: None,
                finished_summary: false,
                added: false,
                numbers: Vec::new(),
                pi: None,
                parts: Vec::new(),
                source_parts: None,
            })
            .collect();
        if control == Control::OmittedMessage {
            messages.remove(messages.len() / 2);
        }
        let newest = messages.last().ok_or("empty synthetic list")?;
        let body: Arc<[u8]> = serde_json::to_vec(&json!({
            "session": destination, "preset": "head", "model": {"provider":"stub", "model":"m"},
            "context_window": 200000, "output_reserve": 0,
            "rules": {"signed_parts":"none", "history_edit_cost":"suffix"},
            "newest": {"mid": newest.mid, "ordinal": newest.entry, "digest": format!("{:x}", Sha256::digest(newest.mid.as_bytes()))},
            "now": 1796412215608_u64, "messages": messages,
            "source_harness": source.harness, "source_session": source.session,
            "source_runner_entries": true,
        }))?.into();
        // Check the bytes we will serve, not the pre-serialization vector:
        // preflight can permit sparse search coordinates and is not proof
        // that this driver preserved every independently observed row.
        let request: MoveRequest = serde_json::from_slice(&body)?;
        let rows = request.messages.as_deref().unwrap_or_default();
        if rows.len() != coordinates.len()
            || rows.iter().zip(coordinates).any(|(row, (ordinal, mid))| {
                row.entry != Some(*ordinal)
                    || row.source_entry != Some(Some(*ordinal))
                    || row.source_mid.as_ref() != Some(mid)
            })
        {
            return Err("synthetic list does not cover every stored message".into());
        }
        let params = json!({
            "switch_id": &target.session, "source": source, "destination": destination,
            "list": {"id":"rehearsal-list", "bytes":body.len(), "messages":coordinates.len(),
                     "sha256":format!("{:x}", Sha256::digest(&body)), "served_by":"destination"},
        });
        Ok(Self {
            target,
            body,
            params,
        })
    }

    fn runner(&self) -> Result<PageRunner> {
        let params: MoveParams = serde_json::from_value(self.params.clone())?;
        Ok(PageRunner {
            bytes: Arc::clone(&self.body),
            chat: params.destination.session_ref(),
            pages: Arc::default(),
        })
    }
}

#[derive(Clone)]
struct PageRunner {
    bytes: Arc<[u8]>,
    chat: SessionRef,
    pages: Arc<AtomicUsize>,
}

impl RunnerClient for PageRunner {
    async fn harness_move_list_page(
        &self,
        chat: &SessionRef,
        request: Value,
    ) -> std::result::Result<Vec<u8>, ClientError> {
        if chat != &self.chat || request["list_id"] != "rehearsal-list" {
            return Err(ClientError::new("unexpected rehearsal list or route"));
        }
        let offset = request["offset"].as_u64().unwrap() as usize;
        let limit = request["limit"].as_u64().unwrap() as usize;
        let chunk = if self.chat.harness == "runner" {
            316
        } else if offset == 0 {
            73
        } else {
            list::PAGE_LIMIT as usize
        };
        if offset >= self.bytes.len() {
            return Err(ClientError::new("unexpected rehearsal page offset"));
        }
        let end = (offset + limit.min(chunk)).min(self.bytes.len());
        self.pages.fetch_add(1, Ordering::Relaxed);
        let data = base64::engine::general_purpose::STANDARD.encode(&self.bytes[offset..end]);
        crate::transport::decode_list_page(
            &serde_json::to_vec(&json!({
                "list_id":"rehearsal-list", "offset":offset, "data_base64":data,
                "next_offset":(end < self.bytes.len()).then_some(end),
            }))
            .unwrap(),
        )
    }

    async fn read(
        &self,
        _: &SessionRef,
        _: cortexkit_role_compaction::read::ReadRequest,
    ) -> std::result::Result<cortexkit_role_compaction::read::ReadPage, ClientError> {
        panic!("rehearsal attempted a runner transcript read")
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> std::result::Result<ApplyViewAnswer, ClientError> {
        panic!("rehearsal attempted to apply a runner view")
    }

    async fn applied_view(
        &self,
        _: &SessionRef,
    ) -> std::result::Result<AppliedViewAnswer, ClientError> {
        panic!("rehearsal attempted to read a runner view")
    }

    async fn send(
        &self,
        _: &SessionRef,
        _: SendRequest,
    ) -> std::result::Result<SendReply, ClientError> {
        panic!("rehearsal attempted a model turn")
    }

    async fn send_child(
        &self,
        _: &Child,
        _: SendRequest,
    ) -> std::result::Result<SendReply, ClientError> {
        panic!("rehearsal attempted a child model turn")
    }

    async fn child_result(
        &self,
        _: &Child,
        _: RunResultRequest,
    ) -> std::result::Result<RunResult, ClientError> {
        panic!("rehearsal attempted to read a child model run")
    }
}

impl Router for PageRunner {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> std::result::Result<cortexkit_role_routing::select::SelectAnswer, RouteError> {
        panic!("rehearsal attempted to select a model")
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        panic!("rehearsal attempted to report model usage")
    }
}

async fn settle(
    module: &Module<PageRunner>,
    operation: &'static str,
    params: &Value,
) -> Result<Outcome> {
    tokio::time::timeout(STEP_LIMIT, settle_module(module, operation, params))
        .await
        .map_err(|_| format!("timed out waiting for {operation}").into())
}

fn code(code: &str) -> Result<&str> {
    // Error messages and arbitrary detail values can contain excerpts or
    // paths. Only wire codes (and numeric obstacle counts) enter the report.
    if code.is_empty()
        || code.len() > 80
        || !code
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        return Err("unrecognized answer code".into());
    }
    if code == "internal_error" {
        return Err("service answered internal_error".into());
    }
    Ok(code)
}

fn summarize_check(answer: &Outcome) -> Result<Value> {
    match answer {
        Err(refusal) => {
            let cause = refusal
                .detail
                .as_ref()
                .and_then(|d| d["cause"].as_str())
                .map(code)
                .transpose()?;
            if refusal.code == list::LIST_UNREADABLE && cause == Some("deadline") {
                return Err("move.check timed out reading the move list".into());
            }
            Ok(json!({"code":code(&refusal.code)?, "cause":cause}))
        }
        Ok(value) if value["state"] == "done" && value["ok"] == true => Ok(
            json!({"code":"ok", "summaries":value["summaries"], "messages":value["messages"],
                "hidden_unsummarized":value["hidden_unsummarized"]}),
        ),
        Ok(value) if value["state"] == "done" && value["ok"] == false => {
            let mut obstacles = BTreeMap::new();
            for obstacle in value["obstacles"]
                .as_array()
                .ok_or("missing move.check obstacles")?
            {
                obstacles.insert(
                    code(obstacle["code"].as_str().ok_or("missing obstacle code")?)?,
                    obstacle["count"].as_u64().ok_or("missing obstacle count")?,
                );
            }
            if obstacles.is_empty() {
                return Err("move.check refused without obstacles".into());
            }
            Ok(json!({"code":"obstacles", "obstacles":obstacles,
                "hidden_unsummarized":value["hidden_unsummarized"]}))
        }
        Ok(_) => Err("unrecognized move.check answer".into()),
    }
}

fn placeholder(
    pair: &Pair,
    chat: &Chat,
    coordinates: &[(u64, String)],
    count: u64,
) -> Result<Option<ValidatedCompartment>> {
    let conn = read_db(&pair.context)?;
    // The synthetic destination list preserves source ordinals. Wrap-up
    // summarizes only its tail, not older gaps on either side of the saved cut.
    let cut = conn.query_row(
        "SELECT COALESCE((SELECT end_message FROM compartments WHERE harness=?1 AND session_id=?2 ORDER BY sequence DESC LIMIT 1),0)",
        params![chat.name.harness, chat.name.session],
        |row| crate::store::read_unsigned::<u64>(row, 0),
    )?.min(chat.messages.saturating_sub(1));
    let runner = chat.runner.as_deref().map_err(|why| *why)?;
    let recorded_cut = Store::open_for_move(&pair.sessions)?
        .move_source_cut(Some(runner), &chat.name.harness, &chat.name.session)?
        .unwrap_or(cut)
        .min(cut);
    let mut statement = conn.prepare("SELECT sequence,start_message,end_message FROM compartments WHERE harness=?1 AND session_id=?2 ORDER BY start_message,end_message")?;
    let mut ranges = statement.query(params![chat.name.harness, chat.name.session])?;
    let mut next = 1;
    let mut sequence = 0u64;
    let mut uncovered = Vec::new();
    while let Some(row) = ranges.next()? {
        sequence = sequence.max(crate::store::read_unsigned::<u64>(row, 0)?);
        let first = crate::store::read_unsigned::<u64>(row, 1)?.min(chat.messages);
        let last = crate::store::read_unsigned::<u64>(row, 2)?.min(chat.messages);
        if first > next {
            uncovered.push((next, first - 1));
        }
        next = next.max(last + 1);
    }
    if next < chat.messages {
        uncovered.push((next, chat.messages - 1));
    }
    let mut interior_count = 0;
    let mut tail_count = 0;
    let mut tail = Vec::new();
    for (from, through) in uncovered {
        interior_count += (through.min(cut) + 1).saturating_sub(from.max(recorded_cut + 1));
        if through > cut {
            let from = from.max(cut + 1);
            tail_count += through - from + 1;
            tail.push((from, through));
        }
    }
    if tail_count + interior_count != count {
        return Err("saved summary gaps disagree with move.check".into());
    }
    if interior_count != 0 {
        // A visible interior gap is not something wrap-up can cover.
        return Ok(None);
    }
    let [(from, through)] = tail.as_slice() else {
        return Ok(None);
    };
    let marker = "rehearsal placeholder";
    Ok(Some(ValidatedCompartment {
        sequence: sequence + 1,
        start_message: *from,
        end_message: *through,
        start_message_id: coordinates[(*from - 1) as usize].1.clone(),
        end_message_id: coordinates[(*through - 1) as usize].1.clone(),
        title: marker.into(),
        content: marker.into(),
        p1: Some(marker.into()),
        p2: Some(marker.into()),
        p3: Some(marker.into()),
        p4: Some(marker.into()),
        importance: Some(50),
        episode_type: None,
    }))
}

fn publish(pair: &Pair, chat: &Chat, summary: &ValidatedCompartment) -> Result<()> {
    ContextDb::open_for_move(&pair.context)?.append_compartments(
        &chat.name.harness,
        &chat.name.session,
        std::slice::from_ref(summary),
        1796412215608,
    )?;
    Ok(())
}

#[derive(Clone, Serialize)]
struct ReportRow {
    harness: String,
    chat: String,
    messages: u64,
    target: String,
    check: Value,
    prepared_check: Value,
    wrap_up: &'static str,
    run: Value,
    check_ms: f64,
    prepared_check_ms: Option<f64>,
    run_ms: Option<f64>,
    comparison_ms: Option<f64>,
    service_scan: Option<Audit>,
    reference_scan: Option<Audit>,
    service_integrity_ms: Option<f64>,
    reference_integrity_ms: Option<f64>,
    writes: u64,
    longest_hold_ms: f64,
    hold_over_100_ms: bool,
    comparison: &'static str,
    kept_copy: Option<PathBuf>,
    failure_phase: Option<&'static str>,
}

impl ReportRow {
    fn new(chat: &Chat, target: &str) -> Self {
        Self {
            harness: chat.name.harness.clone(),
            chat: chat.name.short(),
            messages: chat.messages,
            target: target.into(),
            check: Value::Null,
            prepared_check: Value::Null,
            wrap_up: "none",
            run: Value::Null,
            check_ms: 0.0,
            prepared_check_ms: None,
            run_ms: None,
            comparison_ms: None,
            service_scan: None,
            reference_scan: None,
            service_integrity_ms: None,
            reference_integrity_ms: None,
            writes: 0,
            longest_hold_ms: 0.0,
            hold_over_100_ms: false,
            comparison: "not_run",
            kept_copy: None,
            failure_phase: None,
        }
    }
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

struct Finished {
    pair: Pair,
    runner: PageRunner,
    snapshot: Snapshot,
    clock: u64,
}

impl Finished {
    fn restart(&self, level: Level) -> Result<()> {
        drop(startup::open_unchanged(
            &self.pair,
            self.runner.clone(),
            self.clock,
        )?);
        self.snapshot
            .same_all(
                &Snapshot::read(&self.pair, level, &[], false, "restart")?,
                level,
            )
            .map_err(|error| format!("startup repair: {error}").into())
    }
}

struct Case<'a> {
    baseline: &'a Pair,
    baseline_rows: &'a Snapshot,
    case_index: usize,
    directory: &'a Path,
    restart_copy: Option<&'a Path>,
    chat: &'a Chat,
    work: &'a SyntheticMove,
    coordinates: &'a [(u64, String)],
    control: Control,
    level: Level,
    clock: u64,
    progress: &'a std::sync::mpsc::Sender<Progress>,
}

impl Case<'_> {
    async fn run(self, row: &mut ReportRow) -> Result<Option<Finished>> {
        let Self {
            baseline,
            baseline_rows,
            case_index,
            directory,
            restart_copy,
            chat,
            work,
            coordinates,
            control,
            level,
            clock,
            progress,
        } = self;
        case_step(progress, row, "copying the service stores", false)?;
        let service = baseline.copy_to(&directory.join("service"))?;
        let page_runner = work.runner()?;
        let mut module = startup::open_unchanged(&service, page_runner.clone(), clock)?;
        let mut names = Compared {
            source: &chat.name,
            target: &work.target,
            service_record: false,
            global_delta: false,
            placeholder: false,
        };

        case_step(progress, row, "move.check on the untouched copy", false)?;
        let meter = timing::Meter::for_path(&service.context);
        let started = Instant::now();
        let check = settle(&module, MOVE_CHECK, &work.params).await?;
        row.check_ms = millis(started.elapsed());
        row.check = summarize_check(&check)?;
        if meter.result().0 != 0 {
            return Err("move.check wrote to the stores".into());
        }
        drop(meter);
        let mut summary = None;
        if row.check["code"] != "ok" {
            let obstacles = row.check["obstacles"].as_object();
            if let Some(count) = obstacles
                .filter(|o| o.len() == 1)
                .and_then(|o| o.get(WRAPUP_REQUIRED))
                .and_then(Value::as_u64)
            {
                summary = placeholder(&service, chat, coordinates, count)?;
                if summary.is_none() {
                    row.comparison = "several_uncovered_ranges";
                }
            }
            if summary.is_none() {
                case_step(
                    progress,
                    row,
                    "checking that the refusal wrote nothing",
                    true,
                )?;
                let after = Snapshot::read(&service, level, &[], false, "refused check")?;
                row.service_scan = Some(after.audit.clone());
                baseline_rows.same_all(&after, level)?;
                return Ok(None);
            }
        }

        let reference_path = directory.join("reference");
        let reference = if let Some(summary) = &summary {
            case_step(
                progress,
                row,
                "publishing and cloning the prepared stores",
                false,
            )?;
            drop(module);
            publish(&service, chat, summary)?;
            // A first summary can create a randomly generated history ID.
            // Fork only after publication closes, so both movers start with
            // the same stored values without normalizing away any column.
            let reference = service.copy_to(&reference_path)?;
            module = startup::open_unchanged(&service, page_runner.clone(), clock)?;
            names.placeholder = true;
            case_step(
                progress,
                row,
                "move.check after placeholder publication",
                false,
            )?;
            let started = Instant::now();
            let meter = timing::Meter::for_path(&service.context);
            row.prepared_check =
                summarize_check(&settle(&module, MOVE_CHECK, &work.params).await?)?;
            row.prepared_check_ms = Some(millis(started.elapsed()));
            if meter.result().0 != 0 {
                return Err("prepared move.check wrote to the stores".into());
            }
            if row.prepared_check["code"] != "ok" {
                return Err("move.check did not pass after placeholder publication".into());
            }
            row.wrap_up = "placeholder";
            reference
        } else {
            case_step(progress, row, "copying the reference stores", false)?;
            row.wrap_up = "stored";
            baseline.copy_to(&reference_path)?
        };

        case_step(progress, row, "move.run through the service", false)?;
        let meter = timing::Meter::for_path(&service.context);
        let started = Instant::now();
        let moved = settle(&module, MOVE_RUN, &work.params)
            .await?
            .map_err(|error| format!("move.run refused: {}", error.code))?;
        row.run_ms = Some(millis(started.elapsed()));
        if moved["state"] != "done" {
            return Err("move.run did not finish".into());
        }
        row.run = json!({"code":"done", "tag_checkpoint":moved["tag_checkpoint"]});
        let (writes, hold) = meter.result();
        row.writes = writes;
        row.longest_hold_ms = millis(hold);
        row.hold_over_100_ms = hold > Duration::from_millis(100);
        if writes == 0 {
            return Err("the write timing observer saw no move transactions".into());
        }

        case_step(
            progress,
            row,
            "repeat move.run reading the saved reply",
            false,
        )?;
        let pages = page_runner.pages.load(Ordering::Relaxed);
        let repeated = settle(&module, MOVE_RUN, &work.params)
            .await?
            .map_err(|error| format!("repeat move.run refused: {}", error.code))?;
        if result_bytes(&moved) != result_bytes(&repeated)
            || page_runner.pages.load(Ordering::Relaxed) != pages
            || meter.result().0 != writes
        {
            return Err(
                "repeat move.run did not return the saved bytes without fetching pages or writing"
                    .into(),
            );
        }
        drop(module);
        drop(meter);
        case_step(
            progress,
            row,
            "checking for startup writes after move.run",
            false,
        )?;
        drop(startup::open_unchanged(
            &service,
            page_runner.clone(),
            clock,
        )?);

        case_step(
            progress,
            row,
            "running the operator mover on the reference copy",
            false,
        )?;
        let request: MoveRequest = serde_json::from_slice(&work.body)?;
        let expected = move_in(
            ContextDb::open_for_move(&reference.context)?,
            &Store::open_for_move(&reference.sessions)?,
            &Settings::default().into(),
            &request,
        )
        .map_err(|_| "reference move_in refused a checked request")?;
        if result_bytes(&moved) != result_bytes(&run_answer(&expected)) {
            return Err("service and reference move answers differ".into());
        }
        fixture::apply_control(control, &service, &reference, &work.target)?;

        let audit_started = Instant::now();
        case_step(progress, row, "validating store-wide deltas", false)?;
        compare::global_deltas(baseline, &service, &names)?;
        compare::global_deltas(baseline, &reference, &names)?;
        names.global_delta = true;
        case_step(progress, row, "scanning the reference stores", true)?;
        let reference_rows = Snapshot::read(
            &reference,
            level,
            std::slice::from_ref(&names),
            true,
            "reference",
        )?;
        row.reference_scan = Some(reference_rows.audit.clone());
        names.service_record = true;
        case_step(progress, row, "scanning the service stores", true)?;
        let service_rows = Snapshot::read(
            &service,
            level,
            std::slice::from_ref(&names),
            true,
            "service",
        )?;
        row.service_scan = Some(service_rows.audit.clone());
        let compare = |level| -> Result<()> {
            baseline_rows.same_others(case_index, &service_rows, level)?;
            baseline_rows.same_others(case_index, &reference_rows, level)?;
            service_rows.same_moved(&reference_rows, level)
        };
        let verdict = compare(level);
        if level == Level::Postings && verdict.is_ok() != compare(Level::Content).is_ok() {
            return Err("postings and content comparisons disagreed on the same pair".into());
        }
        verdict?;
        if control == Control::CheckFixtureEndpoints {
            fixture::check_moved_endpoints(&service, &request)?;
        }
        case_step(
            progress,
            row,
            "checking the service indexes in SQLite",
            true,
        )?;
        row.service_integrity_ms = Some(fts::consistency(&service)?);
        case_step(
            progress,
            row,
            "checking the reference indexes in SQLite",
            true,
        )?;
        row.reference_integrity_ms = Some(fts::consistency(&reference)?);
        row.comparison_ms = Some(millis(audit_started.elapsed()));
        row.comparison = "equal";

        restart_copy
            .map(|path| {
                case_step(
                    progress,
                    row,
                    "cloning the single restart check copy",
                    false,
                )?;
                Ok(Finished {
                    pair: service.copy_to(path)?,
                    runner: page_runner,
                    snapshot: service_rows,
                    clock,
                })
            })
            .transpose()
    }
}

#[derive(Serialize)]
struct Report {
    journal_copy: bool,
    level: Level,
    input_scan: Audit,
    census: BTreeMap<String, Census>,
    pairs_covered: BTreeSet<(String, String)>,
    pairs_not_covered: BTreeSet<(String, String)>,
    startup: &'static str,
    startup_maintenance: Option<startup::Audit>,
    refusals: BTreeMap<String, BTreeMap<String, usize>>,
    rows: Vec<ReportRow>,
}

impl Report {
    fn save(&self, directory: &Path) -> Result<()> {
        let path = directory.join("harness-switch-rehearsal.json");
        let next = directory.join(".next-report.json");
        std::fs::write(&next, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(next, path)?;
        Ok(())
    }

    fn print(&self, directory: &Path) -> Result<()> {
        let path = directory.join("harness-switch-rehearsal.json");
        println!("report: {}", path.display());
        println!(
            "journal copy: {}",
            if self.journal_copy {
                "present"
            } else {
                "absent"
            }
        );
        println!("census: {}", serde_json::to_string(&self.census)?);
        println!("refusals: {}", serde_json::to_string(&self.refusals)?);
        println!(
            "covered: {:?}; not covered: {:?}; startup: {}",
            self.pairs_covered, self.pairs_not_covered, self.startup
        );
        println!("harness/chat messages target check checked_again wrap_up run check_ms checked_again_ms run_ms writes longest_hold_ms comparison_ms comparison");
        for r in &self.rows {
            let ms = |value: Option<f64>| {
                value.map_or_else(|| "-".into(), |value| format!("{value:.3}"))
            };
            println!(
                "{}/{} {} {} {} {} {} {} {:.3} {} {} {} {:.3}{} {} {}",
                r.harness,
                r.chat,
                r.messages,
                r.target,
                r.check,
                r.prepared_check,
                r.wrap_up,
                r.run,
                r.check_ms,
                ms(r.prepared_check_ms),
                ms(r.run_ms),
                r.writes,
                r.longest_hold_ms,
                if r.hold_over_100_ms { "!" } else { "" },
                ms(r.comparison_ms),
                r.comparison
            );
        }
        Ok(())
    }
}

fn logical_size(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        total += if entry.file_type()?.is_dir() {
            logical_size(&entry.path())?
        } else {
            entry.metadata()?.len()
        };
    }
    Ok(total)
}

fn checkpoint_row(
    report: &mut Report,
    directory: &Path,
    work: Option<&Path>,
    row: ReportRow,
) -> Result<()> {
    report.rows.push(row);
    report.save(directory)?;
    let row = report.rows.last().expect("row just written");
    if let Some(work) = work {
        if row.comparison == "failed" {
            for name in ["service", "reference"] {
                let pair = work.join(name);
                if pair.is_dir() {
                    println!("failed copy: {}", pair.display());
                }
            }
        } else {
            std::fs::remove_dir_all(work)?;
        }
    }
    println!("{}/{} end target={} step={} check={} temp_logical_bytes={} service_scan={} reference_scan={} service_integrity_ms={} reference_integrity_ms={}",
        row.harness, row.chat, row.target, row.comparison, row.check["code"], logical_size(directory)?,
        serde_json::to_string(&row.service_scan)?, serde_json::to_string(&row.reference_scan)?,
        serde_json::to_string(&row.service_integrity_ms)?,serde_json::to_string(&row.reference_integrity_ms)?);
    Ok(())
}

fn targets(value: Option<&str>) -> Result<Option<BTreeSet<String>>> {
    value
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .map(|name| {
                    target_runner(name)
                        .ok_or_else(|| "unrecognized MC_SWITCH_TARGETS harness".into())
                        .map(|_| name.to_owned())
                })
                .collect()
        })
        .transpose()
}

async fn rehearse(
    input: Pair,
    output: &Path,
    select: Select,
    explicit_targets: Option<BTreeSet<String>>,
    control: Control,
    level: Level,
    progress: std::sync::mpsc::Sender<Progress>,
) -> Result<Report> {
    progress.send(Progress::Step("waiting for other harness-switch tests"))?;
    let _serial = super::tests::SERIAL.lock().await;
    progress.send(Progress::Step("copying the read-only input baseline"))?;
    let baseline_dir = tempfile::tempdir_in(output)?;
    let baseline = input.copy_to(&baseline_dir.path().join("baseline"))?;
    compare::classify(&baseline)?;
    progress.send(Progress::Step("reading the store census"))?;
    let (mut chats, census) = selection::census(&baseline)?;
    // Unknown explicitly requested names get a row instead of vanishing.
    if let Select::Chats(names) = &select {
        for name in names {
            chats.entry(name.clone()).or_insert_with(|| Chat {
                name: name.clone(),
                messages: 0,
                runner: Err("no_rows"),
            });
        }
    }
    let target_names = explicit_targets
        .clone()
        .unwrap_or_else(|| census.keys().cloned().collect());
    let all_pairs = census
        .keys()
        .flat_map(|source| {
            target_names
                .iter()
                .filter(move |target| source != *target)
                .map(move |target| (source.clone(), target.clone()))
        })
        .collect();
    let mut report = Report {
        journal_copy: input.journal.is_some(),
        level,
        input_scan: Audit::default(),
        census,
        startup: "not_run",
        startup_maintenance: None,
        refusals: BTreeMap::new(),
        pairs_covered: BTreeSet::new(),
        pairs_not_covered: all_pairs,
        rows: Vec::new(),
    };
    let mut rotation = BTreeMap::<&str, usize>::new();
    let quota = match &select {
        Select::Pick(n, _) => Some(*n),
        Select::Chats(_) => None,
    };
    let mut planned = Vec::new();
    let mut compare_cases = Vec::new();
    for chat in selection::picks(&chats, select) {
        if let Err(reason) = chat.runner {
            let mut row = ReportRow::new(chat, "-");
            row.check = json!({"code":"unverifiable_list", "cause":reason});
            planned.push((chat, row, None));
            continue;
        }
        let available: Vec<_> = target_names
            .iter()
            .filter(|target| chat.name.harness != **target && target_runner(target).is_some())
            .collect();
        if available.is_empty() {
            let mut row = ReportRow::new(chat, "-");
            row.check = json!({"code":"no_target"});
            planned.push((chat, row, None));
            continue;
        }
        let destinations = if explicit_targets.is_some() {
            available
        } else {
            let cursor = rotation.entry(&chat.name.harness).or_default();
            let target = available[*cursor % available.len()];
            *cursor += 1;
            vec![target]
        };
        for target in destinations {
            let index = compare_cases.len();
            compare_cases.push((
                &chat.name,
                SyntheticMove::target(chat, target, planned.len()),
            ));
            planned.push((chat, ReportRow::new(chat, target), Some(index)));
        }
    }
    let compare_cases: Vec<_> = compare_cases
        .iter()
        .map(|(source, target)| Compared {
            source,
            target,
            service_record: false,
            global_delta: true,
            placeholder: false,
        })
        .collect();
    report.save(output)?;
    progress.send(Progress::Scan(
        "auditing startup and reading the normalized input digest",
    ))?;
    let clock = crate::app_read::now_ms();
    let (maintenance, baseline_rows) = startup::normalize(
        &baseline,
        startup::runner(),
        level,
        &compare_cases,
        clock,
        |pair| fixture::apply_startup_control(control, pair),
    )?;
    report.input_scan = baseline_rows.audit.clone();
    println!(
        "startup maintenance: {}",
        serde_json::to_string(&maintenance)?
    );
    report.startup_maintenance = Some(maintenance);
    report.save(output)?;
    println!(
        "report: {}; input_scan={}",
        output.join("harness-switch-rehearsal.json").display(),
        serde_json::to_string(&report.input_scan)?
    );
    let restart_copy = output.join("restart-copy");
    let mut finished: Option<Finished> = None;
    let mut moved_chats = BTreeSet::new();
    let mut moved_by_harness = BTreeMap::<&str, usize>::new();
    let result: Result<()> = async {
        for (number, (chat, mut row, index)) in planned.into_iter().enumerate() {
            if quota.is_some_and(|n| {
                moved_by_harness
                    .get(chat.name.harness.as_str())
                    .copied()
                    .unwrap_or(0)
                    >= n
            }) && !moved_chats.contains(&chat.name)
            {
                continue;
            }
            println!(
                "{}/{} start target={} step={}",
                row.harness,
                row.chat,
                row.target,
                if index.is_some() { "prepare" } else { "skip" }
            );
            let Some(case_index) = index else {
                checkpoint_row(&mut report, output, None, row)?;
                continue;
            };
            let directory = tempfile::Builder::new()
                .prefix("move-")
                .tempdir_in(output)?
                .keep();
            progress.send(Progress::Artifact(Some(directory.clone())))?;
            let outcome: Result<_> = async {
                let coordinates = selection::coordinates(&baseline, chat)?;
                let work = SyntheticMove::new(chat, &coordinates, &row.target, number, control)?;
                Case {
                    baseline: &baseline,
                    baseline_rows: &baseline_rows,
                    case_index,
                    directory: &directory,
                    restart_copy: finished.is_none().then_some(restart_copy.as_path()),
                    chat,
                    work: &work,
                    coordinates: &coordinates,
                    control,
                    level,
                    clock,
                    progress: &progress,
                }
                .run(&mut row)
                .await
            }
            .await;
            if let Some(obstacles) = row.check["obstacles"].as_object() {
                let refusals = report.refusals.entry(row.harness.clone()).or_default();
                for code in obstacles.keys() {
                    *refusals.entry(code.clone()).or_default() += 1;
                }
            } else if let Some(code) = row.check["code"].as_str().filter(|code| *code != "ok") {
                *report
                    .refusals
                    .entry(row.harness.clone())
                    .or_default()
                    .entry(code.to_owned())
                    .or_default() += 1;
            }
            if row.comparison == "several_uncovered_ranges" {
                let group = report.census.get_mut(&row.harness).expect("known harness");
                *group.skips.entry("several_uncovered_ranges").or_default() += 1;
            }
            if outcome.is_err() {
                row.comparison = "failed";
                row.kept_copy = Some(directory.clone());
            } else {
                row.failure_phase = None;
            }
            if row.comparison == "equal" {
                if moved_chats.insert(chat.name.clone()) {
                    *moved_by_harness.entry(&chat.name.harness).or_default() += 1;
                }
                let pair = (chat.name.harness.clone(), row.target.clone());
                report.pairs_not_covered.remove(&pair);
                report.pairs_covered.insert(pair);
            }
            progress.send(Progress::Step("saving the chat result"))?;
            checkpoint_row(&mut report, output, Some(&directory), row)?;
            if let Some(moved) = outcome? {
                finished = Some(moved);
            }
            progress.send(Progress::Artifact(None))?;
        }
        if let Some(last) = finished {
            progress.send(Progress::Scan("checking startup repair after all chats"))?;
            progress.send(Progress::Artifact(Some(restart_copy.clone())))?;
            if let Err(error) = last.restart(level) {
                report.startup = "failed";
                println!("failed restart copy: {}", restart_copy.display());
                return Err(error);
            }
            report.startup = "unchanged";
            std::fs::remove_dir_all(restart_copy)?;
        }
        Ok(())
    }
    .await;
    progress.send(Progress::Step("saving the final report"))?;
    report.save(output)?;
    report.print(output)?;
    result?;
    Ok(report)
}

enum Progress {
    Step(&'static str),
    Scan(&'static str),
    CaseStep(Box<ReportRow>, bool),
    Artifact(Option<PathBuf>),
    Done(Box<Result<Report>>),
}

fn case_step(
    progress: &std::sync::mpsc::Sender<Progress>,
    row: &mut ReportRow,
    phase: &'static str,
    audit: bool,
) -> Result<()> {
    row.failure_phase = Some(phase);
    progress.send(Progress::CaseStep(Box::new(row.clone()), audit))?;
    Ok(())
}

/// A separate watchdog bounds synchronous copying, SQLite scans and mover
/// work too: a tokio timeout cannot interrupt a stuck SQLite call or a
/// worker the runtime would otherwise wait for during shutdown.
fn run(
    input: Pair,
    output: &Path,
    select: Select,
    targets: Option<BTreeSet<String>>,
    control: Control,
    level: Level,
) -> Result<Report> {
    let (progress, events) = std::sync::mpsc::channel();
    let worker_output = output.to_owned();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");
        let result = runtime.block_on(rehearse(
            input,
            &worker_output,
            select,
            targets,
            control,
            level,
            progress.clone(),
        ));
        runtime.shutdown_timeout(Duration::from_secs(1));
        let _ = progress.send(Progress::Done(Box::new(result)));
    });
    let mut step = "starting the rehearsal";
    let mut artifact = None::<PathBuf>;
    let mut active = None::<ReportRow>;
    let mut deadline = Instant::now() + STEP_LIMIT;
    loop {
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Progress::Step(next)) => {
                step = next;
                deadline = Instant::now() + STEP_LIMIT;
            }
            Ok(Progress::Scan(next)) => {
                step = next;
                deadline = Instant::now() + AUDIT_LIMIT;
            }
            Ok(Progress::CaseStep(row, audit)) => {
                step = row.failure_phase.expect("watchdog phase");
                active = Some(*row);
                deadline = Instant::now() + if audit { AUDIT_LIMIT } else { STEP_LIMIT };
            }
            Ok(Progress::Artifact(path)) => {
                artifact = path;
                if artifact.is_none() {
                    active = None;
                }
            }
            Ok(Progress::Done(result)) => {
                worker.join().map_err(|_| "rehearsal worker panicked")?;
                return *result;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                interrupted(output, step, artifact, active)?;
                return Err(format!("rehearsal worker stopped while {step}").into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Prevent a late worker from replacing the interrupted row.
                drop(events);
                interrupted(output, step, artifact, active)?;
                return Err(format!("timed out while {step}").into());
            }
        }
    }
}

fn interrupted(
    output: &Path,
    step: &'static str,
    artifact: Option<PathBuf>,
    active: Option<ReportRow>,
) -> Result<()> {
    if let Some(path) = &artifact {
        println!("failed copy: {}", path.display());
    }
    let path = output.join("harness-switch-rehearsal.json");
    if !path.try_exists()? {
        return Ok(());
    }
    let mut report: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    if let Some(mut row) = active {
        row.comparison = "failed";
        row.failure_phase = Some(step);
        row.kept_copy = artifact;
        let rows = report["rows"]
            .as_array_mut()
            .ok_or("report has no chat rows")?;
        if rows
            .last()
            .is_some_and(|last| last["chat"] == row.chat && last["target"] == row.target)
        {
            rows.pop();
        }
        rows.push(serde_json::to_value(row)?);
    } else {
        report["failure_phase"] = json!(step);
        if artifact.is_some() {
            report["startup"] = json!("failed");
        }
    }
    let next = output.join(".interrupted-report.json");
    std::fs::write(&next, serde_json::to_vec_pretty(&report)?)?;
    std::fs::rename(next, path)?;
    Ok(())
}

/// A prebuilt binary uses the operator's current directory, not the build
/// machine's source path. Only the canonical scratch directory is needed.
pub(crate) fn operator_scratch() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    // Cargo sets the test's current directory to the package root. A
    // standalone invocation is run from the root chosen by the operator.
    let root = if cwd.ends_with("crates/mc-module") {
        cwd.parent().and_then(Path::parent).expect("workspace root")
    } else {
        &cwd
    };
    let spelling = root.join("target/scratch");
    if spelling.canonicalize()? != spelling {
        return Err("target/scratch must not be a symbolic link".into());
    }
    Ok(spelling)
}

#[test]
#[ignore = "manual harness-switch rehearsal over guarded copies; see MC_SWITCH_* in the module comment"]
fn harness_switch_rehearse_on_store_copies() -> Result<()> {
    let scratch = operator_scratch()?;
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let input = selection::inputs(
        &std::env::var("MC_SWITCH_CONTEXT_COPY")?,
        &std::env::var("MC_SWITCH_SESSIONS_COPY")?,
        std::env::var("MC_SWITCH_JOURNAL_COPY").ok().as_deref(),
        &scratch,
        &home,
    )?;
    let output = tempfile::Builder::new()
        .prefix("harness-switch-rehearsal-")
        .tempdir_in(scratch)?;
    let output = output.keep();
    run(
        input,
        &output,
        Select::from_env()?,
        targets(std::env::var("MC_SWITCH_TARGETS").ok().as_deref())?,
        Control::None,
        Level::from_env()?,
    )?;
    Ok(())
}
