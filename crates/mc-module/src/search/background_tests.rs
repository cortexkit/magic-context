use super::*;
use crate::client::{Child, ClientError};
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Head, ReadPage, Role};
use cortexkit_role_compaction::read::{ReadRequest, Select};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "move_stop_tests.rs"]
mod move_stop_tests;

type ReadRange = (Option<u64>, Option<u64>);

#[derive(Clone, Default)]
struct Fake {
    entries: Arc<Mutex<Vec<Entry>>>,
    reads: Arc<AtomicUsize>,
    read_ranges: Arc<Mutex<Vec<ReadRange>>>,
    fail_read: Arc<AtomicUsize>,
    panic_read: Arc<AtomicUsize>,
    refuse_read: Arc<AtomicUsize>,
    active: Arc<Mutex<std::collections::HashSet<SessionRef>>>,
    pause: Arc<Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    started: Arc<Notify>,
}

fn entries(count: u64, prefix: &str) -> Vec<Entry> {
    (1..=count)
        .map(|n| {
            Entry::new(
                n,
                format!("{prefix}-{n}"),
                Role::User,
                n,
                vec![Part::new(
                    format!("p{n}"),
                    PartBody::Text {
                        text: format!("{prefix} searchable message {n}").into(),
                    },
                )],
            )
        })
        .collect()
}

impl Fake {
    fn cursor(&self) -> Option<Cursor> {
        self.entries
            .lock()
            .unwrap()
            .last()
            .map(|e| Cursor::new(e.ordinal, e.mid.clone(), e.digest.clone()))
    }
    fn mark(&self, from: Option<u64>) -> Mark {
        Mark {
            limits: crate::reads::Limits::default(),
            read_wait: Default::default(),
            newest: self.cursor(),
            from,
            reconcile: None,
            base: 1,
            entries: Arc::new(Vec::new()),
            is_subagent: false,
        }
    }
}

impl<T> Progress<T> {
    fn indexed(self) -> T {
        match self {
            Progress::Indexed(value) => value,
            Progress::Stopped(hold) => panic!("expected the chat to be indexed, got {hold:?}"),
        }
    }
}

pub(crate) async fn index_moved_window(
    conn: &mut Connection,
    key: &SessionRef,
    window: Vec<Entry>,
    has_archive: bool,
) -> (Result<bool, String>, usize) {
    let first = window[0].ordinal;
    let archive = if has_archive {
        entries(first - 1, "archived")
    } else {
        Vec::new()
    };
    let client = Fake {
        entries: Arc::new(Mutex::new(
            archive.into_iter().chain(window.iter().cloned()).collect(),
        )),
        ..Fake::default()
    };
    let mut mark = client.mark(None);
    mark.base = first;
    mark.entries = Arc::new(window);
    mark.reconcile = Some(first);
    let result = index_batch(
        &client,
        conn,
        &super::super::messages::IndexGeneration::default(),
        key,
        &mut mark,
        &mut Activity::default(),
    )
    .await;
    (
        result.map(Progress::indexed).map_err(|error| error.message),
        client.reads.load(Ordering::SeqCst),
    )
}

#[derive(Clone)]
pub(super) struct WorkObserver {
    pub(super) log: crate::test_log::ThreadLog,
    pub(super) started: Arc<AtomicUsize>,
}

thread_local! {
    static OBSERVE_NEXT_WORKER: std::cell::RefCell<Option<WorkObserver>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn take_work_observer() -> Option<WorkObserver> {
    OBSERVE_NEXT_WORKER.with_borrow_mut(Option::take)
}

pub(crate) async fn exercise_move_marks(
    path: &std::path::Path,
    key: &SessionRef,
    entries: Vec<Entry>,
    park: impl FnOnce(),
    finish: impl FnOnce(),
) {
    let observer = WorkObserver {
        log: crate::test_log::ThreadLog::new(),
        started: Arc::default(),
    };
    OBSERVE_NEXT_WORKER.with_borrow_mut(|next| {
        assert!(next.replace(observer.clone()).is_none());
    });
    let client = Arc::new(Fake {
        entries: Arc::new(Mutex::new(entries)),
        ..Fake::default()
    });
    let worker = Background::new(
        client.clone(),
        path.to_owned(),
        Arc::new(Default::default()),
    );
    struct PausedRead<'a>(&'a Fake, Arc<tokio::sync::Semaphore>);
    impl Drop for PausedRead<'_> {
        fn drop(&mut self) {
            *self.0.pause.lock().unwrap() = None;
            self.1.add_permits(1);
        }
    }
    let pause = PausedRead(client.as_ref(), Arc::new(tokio::sync::Semaphore::new(0)));
    *client.pause.lock().unwrap() = Some(pause.1.clone());
    worker.mark(key, client.mark(None));
    client.started.notified().await;
    park();
    worker.mark(key, client.mark(None));
    let queued_while_running = {
        let state = worker.shared.state.lock().unwrap();
        let pending = &state.sessions[key];
        pending.mark.is_some() && pending.running
    };
    assert!(queued_while_running);
    drop(pause);
    worker.idle(key).await.unwrap();
    assert_eq!(
        observer.started.load(Ordering::Relaxed),
        1,
        "the mid-batch notice ran again"
    );
    for _ in 0..2 {
        worker.mark(key, client.mark(None));
        worker.idle(key).await.unwrap();
    }
    finish();
    worker.mark(key, client.mark(None));
    worker.idle(key).await.unwrap();
    let idle = {
        let state = worker.shared.state.lock().unwrap();
        let pending = &state.sessions[key];
        pending.mark.is_none() && !pending.queued && !pending.running
    };
    assert!(idle);
    assert_eq!(observer.started.load(Ordering::Relaxed), 4);
    let logs = observer.log.text();
    assert_eq!(
        logs.matches("background search indexing stopped for a local move")
            .count(),
        1,
        "expected one stop log: {logs}"
    );
    assert!(logs.contains("session_moving"), "{logs}");
    assert!(
        !logs.contains("updating the background search index failed"),
        "{logs}"
    );
}

pub(crate) fn replace_move_test_suffix(
    conn: &mut Connection,
    key: &SessionRef,
    entries: Vec<Entry>,
) {
    let entries = Arc::new(entries);
    let client = Fake {
        entries: Arc::new(Mutex::new(entries.as_ref().clone())),
        ..Fake::default()
    };
    let mut mark = client.mark(Some(entries[0].ordinal));
    mark.entries = entries;
    let more = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(batch(
            &client,
            conn,
            &Default::default(),
            key,
            &mut mark,
            &mut Activity::default(),
        ))
        .unwrap()
        .indexed();
    assert!(!more);
}

impl RunnerClient for Fake {
    async fn read(&self, key: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        assert!(
            self.active.lock().unwrap().insert(key.clone()),
            "overlapping reads for a session"
        );
        let pause = self.pause.lock().unwrap().clone();
        if let Some(pause) = pause {
            self.started.notify_one();
            pause.acquire().await.unwrap().forget();
        }
        let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if self.refuse_read.load(Ordering::SeqCst) == n {
            self.active.lock().unwrap().remove(key);
            return Err(ClientError::refused(
                cortexkit_role_compaction::wire::codes::COMPACTION_NOT_PERMITTED,
                "provider is no longer allowed",
            ));
        }
        if self.panic_read.load(Ordering::SeqCst) == n {
            self.active.lock().unwrap().remove(key);
            panic!("injected runner read panic");
        }
        if self.fail_read.load(Ordering::SeqCst) == n {
            self.active.lock().unwrap().remove(key);
            return Err(ClientError::new("injected read failure"));
        }
        let Select::After {
            after_ordinal,
            limit,
        } = request.select
        else {
            panic!("not a compact catch-up read")
        };
        self.read_ranges
            .lock()
            .unwrap()
            .push((after_ordinal, limit));
        if let Some(limit) = limit {
            assert!((1..=PAGE_ENTRIES).contains(&limit));
        }
        let all = self.entries.lock().unwrap();
        let page: Vec<_> = all
            .iter()
            .skip(after_ordinal.unwrap_or(0) as usize)
            .take(limit.map_or(usize::MAX, |limit| limit as usize))
            .cloned()
            .collect();
        let mut head = Head::new();
        head.newest = all
            .last()
            .map(|e| Cursor::new(e.ordinal, e.mid.clone(), e.digest.clone()));
        self.active.lock().unwrap().remove(key);
        Ok(ReadPage::new(page, head))
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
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
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!()
    }
}

impl crate::routing::Router for Fake {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!()
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        unreachable!()
    }
}

#[tokio::test]
async fn a_stalled_background_read_does_not_hold_rides_pre_user_or_another_session() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::notice::{Conditions, NoticeRequest};
    use cortexkit_role_compaction::ride::{RideCause, RideRequest};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    let f = Fixture::new(3);
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let other = SessionRef::new("runner", "pi", "other");
    let model = ModelRef::new("test", "model");
    let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
    for key in [&f.key, &other] {
        let setup = SetupRequest::new(
            "head",
            model.clone(),
            1_000_000,
            128_000,
            rules.clone(),
            vec![],
            1,
        )
        .with_newest(f.client.cursor().unwrap());
        module
            .setup(
                Route {
                    session: key.clone(),
                    project: None,
                    workdir: None,
                    agent_id: None,
                },
                setup,
            )
            .unwrap();
        module.idle(key).await.unwrap();
    }
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    let mut all = entries(4, "old");
    let added = all.pop().unwrap();
    f.client.entries.lock().unwrap().push(added.clone());
    let conditions: Conditions=serde_json::from_value(serde_json::json!({"model":model,"context_window":1000000,"output_reserve":128000,"rules":rules,"now":2,"last_prompt_tokens":436000})).unwrap();
    let mut request =
        NoticeRequest::new(1, conditions.clone()).with_newest(f.client.cursor().unwrap());
    request.entries = vec![added];
    module.notice(&f.key, request).unwrap();
    let gap_worker = f.worker();
    let gap = SessionRef::new("runner", "pi", "missing-archive");
    gap_worker.mark(&gap, f.client.mark(None));
    f.client.started.notified().await;
    tokio::time::timeout(Duration::from_millis(500), async {
        module.idle_foreground(&f.key).await.unwrap();
        for key in [&f.key, &other] {
            module
                .pre_user(key, "continue with the focused verification", 2)
                .await;
            module
                .ride(
                    key,
                    RideRequest::new(vec![RideCause::SurfaceChange], 500, conditions.clone()),
                )
                .await
                .unwrap();
        }
    })
    .await
    .expect("foreground work waited for a stalled background runner read");
    *f.client.pause.lock().unwrap() = None;
    pause.add_permits(1);
    module.search_idle(&f.key).await.unwrap();
    gap_worker.idle(&gap).await.unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    key: SessionRef,
    client: Arc<Fake>,
}

#[tokio::test]
async fn stop_session_does_not_cancel_the_chat_search_index() {
    use crate::{module::Module, pass::Settings};

    let f = Fixture::new(1);
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    f.client.started.notified().await;

    let module = Module::new((*f.client).clone(), Settings::default(), None, None);
    let key = cortexkit_role_tool_provider::stop_session::SessionKey::new(
        &f.key.runner,
        &f.key.harness,
        &f.key.session,
    );
    assert!(module
        .stop_session(key, "stop-index".into())
        .await
        .items
        .is_empty());
    *f.client.pause.lock().unwrap() = None;
    pause.add_permits(1);
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(1);
}

impl Fixture {
    fn new(count: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        ContextDb::create_for_tests(&path).unwrap();
        let client = Arc::new(Fake::default());
        *client.entries.lock().unwrap() = entries(count, "old");
        Self {
            _dir: dir,
            path,
            key: SessionRef::new("runner", "pi", "session"),
            client,
        }
    }
    fn worker(&self) -> Background {
        Background::new(self.client.clone(), self.path.clone(), Arc::default())
    }
    fn assert_rows(&self, expected: usize) {
        let conn = Connection::open(&self.path).unwrap();
        let source: usize = conn
            .query_row("SELECT COUNT(*) FROM message_history_source", [], |r| {
                crate::store::read_unsigned(r, 0)
            })
            .unwrap();
        let fts: usize = conn
            .query_row("SELECT COUNT(*) FROM message_history_fts", [], |r| {
                crate::store::read_unsigned(r, 0)
            })
            .unwrap();
        let distinct: usize = conn
            .query_row(
                "SELECT COUNT(DISTINCT message_ordinal) FROM message_history_fts",
                [],
                |r| crate::store::read_unsigned(r, 0),
            )
            .unwrap();
        assert_eq!((source, fts, distinct), (expected, expected, expected));
        assert_eq!(
            super::super::messages::watermark(&conn, &self.key.session).unwrap(),
            expected as i64
        );
    }
}

#[tokio::test]
async fn diagnostics_background_abandoned_lock_and_non_wal_writes_are_counted_but_read_failures_are_not(
) {
    for (mode, error_fragment, code) in [
        ("locked", "locked", Some("sqlite_lock")),
        ("not_wal", "context_wal_required:", Some("store_open_error")),
        ("read", "injected read failure", None),
    ] {
        let f = Fixture::new(1);
        let evidence = Arc::new(crate::diagnostics_findings::Events::at_test_time(
            1_800_000_000_000,
        ));
        let worker = Background::new_observed(
            f.client.clone(),
            f.path.clone(),
            Arc::default(),
            evidence.clone(),
        );
        let conn = Connection::open(&f.path).unwrap();
        match mode {
            "locked" => {
                // Open the worker's own connection before taking the lock to
                // exercise the batch write, not connection setup.
                let warm = SessionRef::new(&f.key.runner, &f.key.harness, "warm-up");
                worker.mark(&warm, f.client.mark(None));
                worker.idle(&warm).await.unwrap();
                conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            }
            "not_wal" => conn.execute_batch("PRAGMA journal_mode=DELETE").unwrap(),
            _ => {}
        }
        for attempt in 1..=3 {
            if mode == "read" {
                f.client.fail_read.store(attempt, Ordering::SeqCst);
            }
            worker.mark(&f.key, f.client.mark(None));
            let error = worker.idle(&f.key).await.unwrap_err();
            assert!(error.contains(error_fragment), "{mode}, {attempt}: {error}");
            let findings = evidence.test_findings();
            if let Some(code) = code.filter(|_| attempt == 3) {
                assert_eq!(findings.as_array().unwrap().len(), 1, "{findings}");
                let finding = &findings[0];
                assert_eq!(finding["check"], "index_write_failures");
                assert_eq!(finding["count"], 3);
                let samples = finding["samples"].as_array().unwrap();
                assert_eq!(samples.len(), 3);
                assert!(
                    samples
                        .iter()
                        .all(|s| s["code"] == code && s["chat_id"] == f.key.session),
                    "{mode}: {findings}"
                );
            } else {
                assert_eq!(findings, serde_json::json!([]), "{mode}, {attempt}");
            }
        }
        if mode == "locked" {
            conn.execute_batch("ROLLBACK").unwrap();
        }
    }
}

fn last_active(conn: &Connection, key: &SessionRef) -> Option<i64> {
    conn.query_row(
        "SELECT last_response_time FROM session_meta WHERE harness=?1 AND session_id=?2",
        params![key.harness, key.session],
        |row| row.get::<_, Option<i64>>(0),
    )
    .optional()
    .unwrap()
    .flatten()
}

fn count_activity_writes(conn: &Connection) -> usize {
    conn.query_row("SELECT COUNT(*) FROM activity_writes", [], |row| {
        crate::store::read_unsigned(row, 0)
    })
    .unwrap()
}

fn track_activity_writes(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE activity_writes (at INTEGER);
         CREATE TRIGGER activity_insert AFTER INSERT ON session_meta BEGIN
             INSERT INTO activity_writes VALUES (NEW.last_response_time);
         END;
         CREATE TRIGGER activity_update AFTER UPDATE ON session_meta BEGIN
             INSERT INTO activity_writes VALUES (NEW.last_response_time);
         END;",
    )
    .unwrap();
}

// Kept verbatim from get_sessions in packages/dashboard/src-tauri/src/db.rs.
const DASHBOARD_LIST_SQL: &str = "
        WITH comp_stats AS (
            SELECT session_id,
                   COUNT(*) AS cnt,
                   MIN(start_message) AS first_start,
                   MAX(end_message) AS last_end
            FROM compartments GROUP BY session_id
        ),
        fact_stats AS (
            SELECT session_id, COUNT(*) AS cnt FROM session_facts GROUP BY session_id
        ),
        note_stats AS (
            SELECT session_id, COUNT(*) AS cnt FROM notes WHERE type = 'session' AND status = 'active' GROUP BY session_id
        )
        SELECT
            sm.session_id,
            COALESCE(cs.cnt, 0),
            COALESCE(fs.cnt, 0),
            COALESCE(ns.cnt, 0),
            cs.first_start,
            cs.last_end,
            sm.last_response_time,
            sm.last_context_percentage,
            sm.is_subagent
        FROM session_meta sm
        LEFT JOIN comp_stats cs ON cs.session_id = sm.session_id
        LEFT JOIN fact_stats fs ON fs.session_id = sm.session_id
        LEFT JOIN note_stats ns ON ns.session_id = sm.session_id
        ORDER BY sm.last_response_time DESC NULLS LAST
    ";

#[tokio::test]
async fn runner_activity_creates_a_minimal_row_returned_by_the_dashboard_list_query() {
    let f = Fixture::new(3);
    let conn = Connection::open(&f.path).unwrap();
    assert_eq!(last_active(&conn, &f.key), None);
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.entries = Arc::new(f.client.entries.lock().unwrap().clone());
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();

    let mut stmt = conn.prepare(DASHBOARD_LIST_SQL).unwrap();
    let mut rows = stmt.query([]).unwrap();
    let row = rows
        .next()
        .unwrap()
        .expect("runner session missing from dashboard");
    assert_eq!(row.get::<_, String>(0).unwrap(), "session");
    for index in 1..=3 {
        assert_eq!(row.get::<_, i64>(index).unwrap(), 0);
    }
    assert_eq!(row.get::<_, Option<i64>>(4).unwrap(), None);
    assert_eq!(row.get::<_, Option<i64>>(5).unwrap(), None);
    assert_eq!(row.get::<_, i64>(6).unwrap(), 3);
    assert_eq!(row.get::<_, f64>(7).unwrap(), 0.0);
    assert_eq!(row.get::<_, i64>(8).unwrap(), 0);
    assert!(rows.next().unwrap().is_none());

    let defaults: (String, Option<String>, i64) = conn
        .query_row(
            "SELECT harness, cache_ttl, counter FROM session_meta WHERE session_id='session'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(defaults, ("pi".into(), None, 0));
}

#[tokio::test]
async fn runner_activity_classifies_new_rows_from_the_session_preset() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    for (preset, expected) in [("worker", 1), ("reader", 1), ("head", 0)] {
        let f = Fixture::new(3);
        let module = Module::new(
            (*f.client).clone(),
            Settings::default(),
            Some(ContextDb::open(&f.path).unwrap()),
            None,
        );
        let route = Route {
            session: f.key.clone(),
            project: None,
            workdir: None,
            agent_id: None,
        };
        let setup = SetupRequest::new(
            preset,
            ModelRef::new("test", "model"),
            1_000_000,
            128_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        )
        .with_newest(f.client.cursor().unwrap());
        module.setup(route, setup).unwrap();
        module.idle_foreground(&f.key).await.unwrap();
        module.search_idle(&f.key).await.unwrap();

        let conn = Connection::open(&f.path).unwrap();
        let is_subagent: i64 = conn
            .query_row(
                "SELECT is_subagent FROM session_meta WHERE harness=?1 AND session_id=?2",
                params![f.key.harness, f.key.session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(is_subagent, expected, "preset {preset}");
        assert_eq!(last_active(&conn, &f.key), Some(3));
    }
}

#[tokio::test]
async fn session_messages_never_enter_the_search_index() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    let f = Fixture::new(3);
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let route = Route {
        session: f.key.clone(),
        project: None,
        workdir: None,
        agent_id: None,
    };
    let setup = SetupRequest::new(
        "session",
        ModelRef::new("test", "model"),
        1_000_000,
        128_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
    .with_newest(f.client.cursor().unwrap());
    module.setup(route, setup).unwrap();
    module.idle_foreground(&f.key).await.unwrap();
    module.search_idle(&f.key).await.unwrap();
    // The historian fence is ordered after earlier jobs on the context writer.
    assert!(module.historian_idle().await.is_none());

    f.assert_rows(0);
    let conn = Connection::open(&f.path).unwrap();
    let metadata = conn
        .query_row(
            "SELECT is_subagent FROM session_meta WHERE harness=?1 AND session_id=?2",
            params![f.key.harness, f.key.session],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(
        metadata,
        crate::preset::HistorySource::CleanSlate.column_value()
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM message_fts_rowid_map", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn coalesced_activity_marks_keep_the_latest_preset_classification() {
    let client = Fake::default();
    let mut held = Some(client.mark(None));
    let mut next = client.mark(None);
    next.is_subagent = true;
    merge(&mut held, next);
    assert!(held.unwrap().is_subagent);
}

#[tokio::test]
async fn runner_activity_uses_the_newest_entry_actually_indexed_in_the_batch() {
    let f = Fixture::new(1_201);
    let mut conn = Connection::open(&f.path).unwrap();
    let mut activity = Activity::default();
    let mut mark = f.client.mark(None);
    assert!(batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut mark,
        &mut activity
    )
    .await
    .unwrap()
    .indexed());
    assert_eq!(last_active(&conn, &f.key), Some(800));
    assert_eq!(
        super::super::messages::watermark(&conn, &f.key.session).unwrap(),
        800
    );
}

#[tokio::test]
async fn runner_activity_throttles_batches_for_sixty_seconds_and_keeps_pending_activity() {
    let f = Fixture::new(2);
    let mut conn = Connection::open(&f.path).unwrap();
    track_activity_writes(&conn);
    let mut activity = Activity::default();
    batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut f.client.mark(None),
        &mut activity,
    )
    .await
    .unwrap();
    assert_eq!(last_active(&conn, &f.key), Some(2));
    assert_eq!(count_activity_writes(&conn), 1);

    // Transcript time can advance by hours between two adjacent batches; the
    // write limit measures elapsed time, not the gap between entry timestamps.
    let mut next = entries(3, "old").pop().unwrap();
    next.written_at = 9_000_000;
    f.client.entries.lock().unwrap().push(next);
    batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut f.client.mark(None),
        &mut activity,
    )
    .await
    .unwrap();
    assert_eq!(
        super::super::messages::watermark(&conn, &f.key.session).unwrap(),
        3
    );
    assert_eq!(last_active(&conn, &f.key), Some(2));
    assert_eq!(count_activity_writes(&conn), 1);

    let first_write = activity.last_write.unwrap();
    activity
        .publish(
            &mut conn,
            &f.key,
            false,
            first_write + Duration::from_millis(59_999),
        )
        .unwrap();
    assert_eq!(count_activity_writes(&conn), 1);
    activity
        .publish(&mut conn, &f.key, false, first_write + ACTIVITY_INTERVAL)
        .unwrap();
    assert_eq!(last_active(&conn, &f.key), Some(9_000_000));
    assert_eq!(count_activity_writes(&conn), 2);
}

#[tokio::test]
async fn runner_activity_does_not_create_metadata_without_an_indexed_entry() {
    let f = Fixture::new(0);
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    assert_eq!(
        last_active(&Connection::open(&f.path).unwrap(), &f.key),
        None
    );
}

#[tokio::test]
async fn runner_activity_refreshes_an_existing_null_timestamp() {
    let f = Fixture::new(3);
    let conn = Connection::open(&f.path).unwrap();
    conn.execute(
        "INSERT INTO session_meta (harness, session_id) VALUES (?1, ?2)",
        params![f.key.harness, f.key.session],
    )
    .unwrap();
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    assert_eq!(last_active(&conn, &f.key), Some(3));
}

#[tokio::test]
async fn runner_activity_is_monotonic_and_scoped_to_the_harness_and_session() {
    let f = Fixture::new(3);
    let mut conn = Connection::open(&f.path).unwrap();
    let plugin_session = SessionRef::new("runner", "pi", "plugin-session");
    for key in [&f.key, &plugin_session] {
        conn.execute(
            "INSERT INTO session_meta (harness, session_id, last_response_time, cache_ttl, counter, is_subagent, last_context_percentage) VALUES (?1, ?2, 1000, '1h', 17, 1, 42.5)",
            params![key.harness, key.session],
        )
        .unwrap();
    }
    track_activity_writes(&conn);
    let mut activity = Activity::default();
    batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut f.client.mark(None),
        &mut activity,
    )
    .await
    .unwrap();
    assert_eq!(last_active(&conn, &f.key), Some(1000));
    assert_eq!(count_activity_writes(&conn), 0);

    f.client
        .entries
        .lock()
        .unwrap()
        .last_mut()
        .unwrap()
        .written_at = 2000;
    let mut mark = f.client.mark(None);
    mark.entries = Arc::new(f.client.entries.lock().unwrap().clone());
    mark.reconcile = Some(1);
    batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &f.key,
        &mut mark,
        &mut activity,
    )
    .await
    .unwrap();
    assert_eq!(last_active(&conn, &f.key), Some(2000));
    assert_eq!(last_active(&conn, &plugin_session), Some(1000));
    assert_eq!(count_activity_writes(&conn), 1);
    let plugin_state: (String, i64, i64, f64) = conn.query_row(
        "SELECT cache_ttl, counter, is_subagent, last_context_percentage FROM session_meta WHERE session_id='session'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(plugin_state, ("1h".into(), 17, 1, 42.5));

    // session_meta has a session-id primary key. A different harness with a
    // colliding ID must neither take over the row nor refresh its idle clock.
    let collision = SessionRef::new("runner", "opencode2", "session");
    let mut other = Activity::default();
    batch(
        f.client.as_ref(),
        &mut conn,
        &Default::default(),
        &collision,
        &mut mark,
        &mut other,
    )
    .await
    .unwrap();
    assert_eq!(last_active(&conn, &collision), None);
    assert_eq!(last_active(&conn, &f.key), Some(2000));
    assert_eq!(count_activity_writes(&conn), 1);
}

#[test]
fn tools_only_plugin_sessions_cannot_post_activity_marks() {
    let route = crate::route::Route {
        session: SessionRef::new("runner", "opencode2", "plugin-session"),
        project: None,
        workdir: None,
        agent_id: None,
    };
    let session = crate::session::Session::tools_only(&route, None);
    assert!(!session.search_enabled());
}

#[tokio::test]
async fn coalesced_batches_fill_the_gap_in_order_without_duplicate_fts_rows() {
    let f = Fixture::new(1_201);
    let worker = f.worker();
    for _ in 0..100 {
        worker.mark(&f.key, f.client.mark(None));
    }
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(1_201);
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(1_201);
}

#[tokio::test]
async fn shared_notice_entries_and_setup_window_need_no_background_runner_read() {
    let f = Fixture::new(501);
    let mut conn = Connection::open(&f.path).unwrap();
    let all = f.client.entries.lock().unwrap().clone();
    super::super::messages::index(&mut conn, &f.key.harness, &f.key.session, &all[..300]).unwrap();
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.base = 301;
    mark.entries = Arc::new(all[300..].to_vec());
    mark.reconcile = Some(301);
    worker.mark(&f.key, mark.clone());
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(501);
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    assert_eq!(
        f.client.reads.load(Ordering::SeqCst),
        0,
        "cached window or inline notice performed a runner round trip"
    );
}

#[tokio::test]
async fn only_a_missing_archive_range_reads_below_the_shared_window() {
    let f = Fixture::new(501);
    let mut conn = Connection::open(&f.path).unwrap();
    let all = f.client.entries.lock().unwrap().clone();
    super::super::messages::index(&mut conn, &f.key.harness, &f.key.session, &all[..250]).unwrap();
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.base = 301;
    mark.entries = Arc::new(all[300..].to_vec());
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(501);
    assert_eq!(
        *f.client.read_ranges.lock().unwrap(),
        vec![(Some(250), Some(50))],
        "read escaped the real durable gap 251..300"
    );
}

#[tokio::test]
async fn a_failed_gap_batch_preserves_the_newer_notices_shared_entries() {
    let f = Fixture::new(3);
    let worker = f.worker();
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    f.client.fail_read.store(1, Ordering::SeqCst);
    worker.mark(&f.key, f.client.mark(None));
    f.client.started.notified().await;
    *f.client.entries.lock().unwrap() = entries(4, "old");
    let mut newer = f.client.mark(None);
    newer.entries = Arc::new(f.client.entries.lock().unwrap().clone());
    worker.mark(&f.key, newer);
    *f.client.pause.lock().unwrap() = None;
    pause.add_permits(1);
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(4);
    assert_eq!(
        f.client.reads.load(Ordering::SeqCst),
        1,
        "retry discarded the newer inline entries"
    );
}

#[tokio::test]
async fn failed_batch_stays_dirty_and_the_next_notice_retries_it() {
    let f = Fixture::new(31);
    let worker = f.worker();
    f.client.fail_read.store(1, Ordering::SeqCst);
    worker.mark(&f.key, f.client.mark(None));
    assert!(worker
        .idle(&f.key)
        .await
        .unwrap_err()
        .contains("injected read failure"));
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(31);
}

#[tokio::test]
async fn a_panicked_batch_clears_running_and_the_next_mark_retries() {
    let f = Fixture::new(13);
    f.client.panic_read.store(1, Ordering::SeqCst);
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    let failed = tokio::time::timeout(Duration::from_secs(1), worker.idle(&f.key))
        .await
        .expect("panic left the indexer running forever");
    assert!(failed.unwrap_err().contains("search batch panicked"));
    assert!(!worker.shared.state.lock().unwrap().sessions[&f.key].running);
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(13);
}

#[tokio::test]
async fn dropping_a_session_guard_forgets_pending_state_and_stale_work_is_safe() {
    let f = Fixture::new(3);
    let worker = f.worker();
    let guard = worker.session_guard(f.key.clone());
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    assert!(worker
        .shared
        .state
        .lock()
        .unwrap()
        .sessions
        .contains_key(&f.key));
    drop(guard);
    assert!(!worker
        .shared
        .state
        .lock()
        .unwrap()
        .sessions
        .contains_key(&f.key));
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(3);
}

#[tokio::test]
async fn forgetting_inflight_work_cannot_overwrite_the_readded_sessions_state() {
    let f = Fixture::new(3);
    let worker = f.worker();
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    worker.mark(&f.key, f.client.mark(None));
    f.client.started.notified().await;
    worker.forget(&f.key);
    worker.mark(&f.key, f.client.mark(None));
    *f.client.pause.lock().unwrap() = None;
    pause.add_permits(1);
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(3);
}

#[tokio::test]
async fn a_revert_removes_unmapped_fts_rows_even_when_the_source_rows_are_gone() {
    let f = Fixture::new(0);
    let conn = Connection::open(&f.path).unwrap();
    conn.execute_batch(
        "UPDATE message_fts_rowid_map_backfill_state SET completed=0,watermark_rowid=0;",
    )
    .unwrap();
    for ordinal in 1..=401 {
        conn.execute("INSERT INTO message_history_fts (session_id,message_ordinal,message_id,role,content) VALUES (?1,?2,?3,'user','legacy searchable text')",params![f.key.session,ordinal,format!("legacy-{ordinal}")]).unwrap();
    }
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(Some(1)));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(0);
}

#[tokio::test]
async fn a_suspended_session_posts_no_search_marks() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    let f = Fixture::new(3);
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let route = Route {
        session: f.key.clone(),
        project: None,
        workdir: None,
        agent_id: None,
    };
    // A refused transcript read suspends compaction and must not independently
    // start a background retry on the very same permission refusal.
    f.client.refuse_read.store(1, Ordering::SeqCst);
    let setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        1_000_000,
        128_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    )
    .with_newest(f.client.cursor().unwrap());
    module.setup(route, setup).unwrap();
    module.idle_foreground(&f.key).await.unwrap();
    module.search_idle(&f.key).await.unwrap();
    assert_eq!(
        f.client.reads.load(Ordering::SeqCst),
        1,
        "suspended Setup still posted background search work"
    );
}

#[tokio::test]
async fn not_wal_stays_dirty_and_only_foreground_open_establishes_wal() {
    let f = Fixture::new(13);
    let conn = Connection::open(&f.path).unwrap();
    conn.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
    let worker = f.worker();
    for _ in 0..2 {
        worker.mark(&f.key, f.client.mark(None));
        assert!(worker
            .idle(&f.key)
            .await
            .unwrap_err()
            .contains("context_wal_required:"));
        assert_eq!(
            conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
        assert!(worker.shared.state.lock().unwrap().sessions[&f.key].warned_non_wal);
        let rows: usize = conn
            .query_row("SELECT COUNT(*) FROM message_history_source", [], |r| {
                crate::store::read_unsigned(r, 0)
            })
            .unwrap();
        assert_eq!(rows, 0);
    }
    drop(conn);
    let foreground = ContextDb::open(&f.path).unwrap();
    foreground.with_connection(|conn| {
        assert_eq!(
            conn.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
                .unwrap(),
            "wal"
        );
        assert_eq!(
            conn.pragma_query_value(None, "synchronous", |r| r.get::<_, u32>(0))
                .unwrap(),
            1
        );
    });
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(13);
}

#[tokio::test]
async fn failed_database_write_retries_without_advancing_the_watermark() {
    let f = Fixture::new(17);
    let worker = f.worker();
    let locked = Connection::open(&f.path).unwrap();
    locked.execute_batch("BEGIN IMMEDIATE;").unwrap();
    worker.mark(&f.key, f.client.mark(None));
    assert!(worker.idle(&f.key).await.is_err());
    locked.execute_batch("ROLLBACK;").unwrap();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(17);
}

/// A chat that goes quiet gets no further mark, so a batch that gave up on a
/// busy store would leave its newest messages out of search.
#[tokio::test]
async fn a_lock_held_longer_than_the_foreground_waits_loses_no_message() {
    let f = Fixture::new(17);
    let worker = f.worker();
    let locked = Connection::open(&f.path).unwrap();
    locked.execute_batch("BEGIN IMMEDIATE;").unwrap();
    worker.mark(&f.key, f.client.mark(None));
    let release = std::thread::spawn(move || {
        std::thread::sleep(3 * crate::context_db::CONTEXT_BUSY_TIMEOUT);
        locked.execute_batch("ROLLBACK;").unwrap();
    });
    worker.idle(&f.key).await.unwrap();
    release.join().unwrap();
    f.assert_rows(17);
}

#[tokio::test]
async fn failed_reconcile_keeps_its_mark_until_the_retry_finishes() {
    let f = Fixture::new(251);
    let mut conn = Connection::open(&f.path).unwrap();
    let original = f.client.entries.lock().unwrap().clone();
    super::super::messages::index(&mut conn, &f.key.harness, &f.key.session, &original).unwrap();
    *f.client.entries.lock().unwrap() = entries(251, "new");
    let mut mark = f.client.mark(None);
    mark.entries = Arc::new(f.client.entries.lock().unwrap().clone());
    mark.reconcile = Some(1);
    conn.execute_batch(
        "CREATE TEMP TRIGGER fail_later BEFORE INSERT ON message_history_source
         WHEN new.message_ordinal = 151 BEGIN SELECT RAISE(ABORT, 'later batch'); END;",
    )
    .unwrap();
    let generation = super::super::messages::IndexGeneration::default();
    let mut activity = Activity::default();
    assert!(index_batch(
        f.client.as_ref(),
        &mut conn,
        &generation,
        &f.key,
        &mut mark,
        &mut activity
    )
    .await
    .unwrap_err()
    .message
    .contains("later batch"));
    assert_eq!(mark.reconcile, Some(1));
    conn.execute_batch("DROP TRIGGER fail_later").unwrap();
    assert!(!index_batch(
        f.client.as_ref(),
        &mut conn,
        &generation,
        &f.key,
        &mut mark,
        &mut activity
    )
    .await
    .unwrap()
    .indexed());
    assert_eq!(mark.reconcile, None);
    f.assert_rows(251);
    assert_eq!(f.client.reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restart_resumes_a_partially_committed_gap_without_duplicates() {
    let f = Fixture::new(501);
    let worker = f.worker();
    f.client.fail_read.store(2, Ordering::SeqCst);
    worker.mark(&f.key, f.client.mark(None));
    assert!(worker.idle(&f.key).await.is_err());
    f.assert_rows(200);
    drop(worker);
    let restarted = f.worker();
    restarted.mark(&f.key, f.client.mark(None));
    restarted.idle(&f.key).await.unwrap();
    f.assert_rows(501);
}

#[tokio::test]
async fn revert_and_replacement_remove_stale_rows_and_restart_detects_a_lost_revert() {
    for lost_event in [false, true] {
        let f = Fixture::new(501);
        let worker = f.worker();
        worker.mark(&f.key, f.client.mark(None));
        worker.idle(&f.key).await.unwrap();
        drop(worker);
        let mut replacement = entries(150, "new");
        replacement[..100].clone_from_slice(&entries(100, "old"));
        *f.client.entries.lock().unwrap() = replacement;
        let restarted = f.worker();
        restarted.mark(&f.key, f.client.mark((!lost_event).then_some(101)));
        restarted.idle(&f.key).await.unwrap();
        f.assert_rows(150);
        let conn = Connection::open(&f.path).unwrap();
        let stale: usize = conn.query_row("SELECT COUNT(*) FROM message_history_source WHERE message_ordinal>100 AND message_id LIKE 'old-%'", [], |r|crate::store::read_unsigned(r, 0)).unwrap();
        assert_eq!(stale, 0);
    }
}

#[tokio::test]
async fn an_inflight_read_coalesces_a_replacement_notice_without_losing_its_floor() {
    let f = Fixture::new(501);
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    let pause = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(pause.clone());
    *f.client.entries.lock().unwrap() = entries(502, "old");
    worker.mark(&f.key, f.client.mark(None));
    f.client.started.notified().await;
    let mut replacement = entries(150, "new");
    replacement[..100].clone_from_slice(&entries(100, "old"));
    *f.client.entries.lock().unwrap() = replacement;
    for _ in 0..20 {
        worker.mark(&f.key, f.client.mark(Some(101)));
    }
    *f.client.pause.lock().unwrap() = None;
    pause.add_permits(1);
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(150);
}

#[tokio::test]
async fn restart_finishes_a_failed_chunked_revert_from_its_durable_dirty_floor() {
    let f = Fixture::new(501);
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    let mut replacement = entries(150, "new");
    replacement[..100].clone_from_slice(&entries(100, "old"));
    *f.client.entries.lock().unwrap() = replacement;
    let conn = Connection::open(&f.path).unwrap();
    conn.execute_batch("CREATE TRIGGER fail_second_delete_chunk BEFORE DELETE ON message_history_source WHEN (SELECT COUNT(*) FROM message_history_source)<301 BEGIN SELECT RAISE(ABORT,'injected deletion failure'); END;").unwrap();
    worker.mark(&f.key, f.client.mark(Some(101)));
    assert!(worker.idle(&f.key).await.is_err());
    let floor: u64 = conn
        .query_row(
            "SELECT dirty_floor_ordinal FROM message_history_index WHERE session_id=?1",
            [&f.key.session],
            |r| crate::store::read_unsigned(r, 0),
        )
        .unwrap();
    assert_eq!(floor, 101);
    drop(worker);
    conn.execute_batch("DROP TRIGGER fail_second_delete_chunk;")
        .unwrap();
    let restarted = f.worker();
    restarted.mark(&f.key, f.client.mark(None));
    restarted.idle(&f.key).await.unwrap();
    f.assert_rows(150);
}

#[tokio::test]
async fn person_facing_setup_reprojects_existing_search_rows_without_changing_the_runner_digest() {
    use super::super::messages;
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    use serde_json::json;

    let f = Fixture::new(3);
    let tool = |name, input| {
        Part::new(
            "tool",
            PartBody::Tool(ToolPart::new("c", name, input, ToolStatus::Completed)),
        )
    };
    let text = || {
        Part::new(
            "text",
            PartBody::Text {
                text: "sent".into(),
            },
        )
    };
    let ordinary = Entry::new(
        1,
        "ordinary",
        Role::Assistant,
        0,
        vec![text(), tool("read", json!({"path":"a.rs"}))],
    );
    let spoken = Entry::new(
        2,
        "spoken",
        Role::Assistant,
        0,
        vec![
            text(),
            tool(
                "say",
                json!({"text":"The sapphire deployment is complete."}),
            ),
        ],
    );
    f.client.entries.lock().unwrap()[..2].clone_from_slice(&[ordinary.clone(), spoken.clone()]);
    let mut conn = Connection::open(&f.path).unwrap();
    let stored = |conn: &Connection, id: &str| -> (String, String, i64) {
        conn.query_row(
            "SELECT source_version,normalized_content_hash,updated_at FROM message_history_source WHERE session_id=?1 AND message_id=?2",
            params![f.key.session,id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap()
    };
    // Seed a row as an older build projected it: the index saw only the text part,
    // but stored the runner's digest for the whole message.
    let mut old = spoken.clone();
    old.parts.truncate(1);
    messages::index(&mut conn, &f.key.harness, &f.key.session, &[ordinary, old]).unwrap();
    conn.execute("UPDATE message_history_source SET updated_at=0", [])
        .unwrap();
    let before_ordinary = stored(&conn, "ordinary");
    let before_spoken = stored(&conn, "spoken");
    assert_eq!(before_spoken.0, spoken.digest.to_string());
    assert!(messages::app_page(
        &conn,
        &crate::storage_name::StorageId::own(&f.key.session),
        "sapphire",
        0,
        10
    )
    .is_empty());

    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    module
        .setup(
            Route {
                session: f.key.clone(),
                project: None,
                workdir: None,
                agent_id: None,
            },
            SetupRequest::new(
                "head",
                ModelRef::new("test", "model"),
                1_000_000,
                128_000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            )
            .with_newest(f.client.cursor().unwrap()),
        )
        .unwrap();
    module.idle(&f.key).await.unwrap();
    assert_eq!(
        messages::app_page(
            &conn,
            &crate::storage_name::StorageId::own(&f.key.session),
            "sapphire",
            0,
            10
        )
        .len(),
        1
    );
    let after_spoken = stored(&conn, "spoken");
    assert_eq!(after_spoken.0, before_spoken.0);
    assert_ne!(after_spoken.1, before_spoken.1);
    assert_eq!(stored(&conn, "ordinary"), before_ordinary);
}

#[tokio::test]
async fn setup_reconciles_an_older_changed_tool_even_when_the_tip_id_did_not_change() {
    use crate::{module::Module, pass::Settings, route::Route};
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
    let f = Fixture::new(5);
    let tool = |output: &str| {
        let mut tool = ToolPart::new(
            "call",
            "read",
            serde_json::json!({"path":"a.rs"}),
            ToolStatus::Completed,
        );
        tool.output = Some(output.into());
        tool.output_bytes = Some(output.len() as u64);
        Entry::new(
            3,
            "tool",
            Role::Assistant,
            3,
            vec![Part::new("tool-part", PartBody::Tool(tool))],
        )
    };
    f.client.entries.lock().unwrap()[2] = tool("old result");
    let module = Module::new(
        (*f.client).clone(),
        Settings::default(),
        Some(ContextDb::open(&f.path).unwrap()),
        None,
    );
    let setup = || {
        SetupRequest::new(
            "head",
            ModelRef::new("test", "model"),
            1_000_000,
            128_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        )
        .with_newest(f.client.cursor().unwrap())
    };
    let route = Route {
        session: f.key.clone(),
        project: None,
        workdir: None,
        agent_id: None,
    };
    module.setup(route.clone(), setup()).unwrap();
    module.idle(&f.key).await.unwrap();
    let tip = f.client.cursor().unwrap();
    f.client.entries.lock().unwrap()[2] = tool("updated result after interrupted notice");
    assert_eq!(f.client.cursor().unwrap(), tip);
    module.setup(route, setup()).unwrap();
    module.idle(&f.key).await.unwrap();
    let conn = Connection::open(&f.path).unwrap();
    let digest:String=conn.query_row("SELECT source_version FROM message_history_source WHERE session_id=?1 AND message_ordinal=3",[&f.key.session],|r|r.get(0)).unwrap();
    assert_eq!(
        digest,
        f.client.entries.lock().unwrap()[2].digest,
        "stale source digest survived Setup reconciliation"
    );
    let source: usize = conn
        .query_row("SELECT COUNT(*) FROM message_history_source", [], |r| {
            crate::store::read_unsigned(r, 0)
        })
        .unwrap();
    let fts: usize = conn
        .query_row("SELECT COUNT(*) FROM message_history_fts", [], |r| {
            crate::store::read_unsigned(r, 0)
        })
        .unwrap();
    assert_eq!(
        (source, fts),
        (5, 4),
        "tool-only output remains excluded from FTS, with one source row per entry"
    );
}
#[test]
fn truncate_removes_legacy_text_without_a_scan_under_the_write_lock() {
    use crate::search::messages::row_map_tests::assert_fts_seeks;

    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch("UPDATE message_fts_rowid_map_backfill_state SET completed=0;
        INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
        VALUES (11,'chat','m1',1,'user','keep'),(12,'chat','m2',2,'user','mapped old'),(13,'chat','m3',3,'user','unmapped old');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('chat',1,11),('chat',2,12);").unwrap();
    let key = cortexkit_role_compaction::read::SessionRef::new("runner", "mock", "chat");
    assert_fts_seeks(&mut conn, false, |conn| {
        assert!(matches!(
            super::truncate_chunk(conn, &Default::default(), &key, 2).unwrap(),
            super::Progress::Indexed(false)
        ));
        assert!(matches!(
            super::truncate_chunk(conn, &Default::default(), &key, 2).unwrap(),
            super::Progress::Indexed(true)
        ));
    });
    let rowid: i64 = conn
        .query_row("SELECT rowid FROM message_history_fts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rowid, 11);
}

/// Truncate the session's index from `from` on, as a revert does, in as many
/// steps as it takes.
pub(crate) fn truncate(conn: &mut Connection, key: &SessionRef, from: u64) {
    let generation = super::super::messages::IndexGeneration::default();
    for _ in 0..100 {
        if let Progress::Indexed(true) = truncate_chunk(conn, &generation, key, from).unwrap() {
            return;
        }
    }
    panic!("the truncation never finished");
}

/// Bring the chat's index level with `entries`, all its messages, as the
/// background thread does after a notice. On a thread of its own, so that a
/// test may call it with or without a runtime.
pub(crate) fn run_indexer(conn: &mut Connection, key: &SessionRef, entries: &[Entry]) {
    let client = Fake {
        entries: Arc::new(Mutex::new(entries.to_vec())),
        ..Fake::default()
    };
    let mut mark = client.mark(None);
    let index = super::super::messages::IndexGeneration::default();
    let mut activity = Activity::default();
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for _ in 0..200 {
            let more = runtime
                .block_on(batch(&client, conn, &index, key, &mut mark, &mut activity))
                .unwrap()
                .indexed();
            if !more {
                return;
            }
        }
        panic!("the indexer never finished");
    };
    std::thread::scope(|scope| scope.spawn(run).join().unwrap());
}
