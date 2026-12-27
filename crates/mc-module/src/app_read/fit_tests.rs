use super::fit::{self, Probe};
use super::fixture_tests::{head, insert, worker, Fixture, EMPTY, PROJECT, T};
use super::*;
use crate::client::{Child, ClientError, RunnerClient};
use crate::module::Module;
use crate::pass::Settings;
use crate::routing::{RouteError, Router};
use crate::store::{Durable, Store};
use cortexkit_role_compaction::{
    notice::Conditions,
    rules::{EditCost, ProviderRules, SignedParts},
    setup::ModelRef,
};
use cortexkit_role_compaction::{
    read::{ReadPage, ReadRequest},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use std::sync::atomic::Ordering;

#[path = "fit/retry_tests.rs"]
mod retry_tests;
#[path = "fit/settings_tests.rs"]
mod settings_tests;

const WORKSPACE: &str = "ws-fit";

fn settings() -> Settings {
    Settings {
        memory_enabled: true,
        memory_budget_tokens: 500,
        mural_enabled: true,
        ..Default::default()
    }
}

fn context(project: &str) -> crate::memory_profile::MemoryContext {
    serde_json::from_value(json!({
        "profile":{"state":"resolved", "candidates":[]},
        "project_id":project,
        "workspace_id":WORKSPACE,
        "stamp":null,
    }))
    .unwrap()
}

fn save_head(store: &Store, accepts_images: bool) {
    save_head_for(store, &head(), accepts_images);
}

fn save_head_for(store: &Store, key: &SessionRef, accepts_images: bool) {
    let mut conditions = Conditions::new(
        ModelRef::new("anthropic", "claude-opus-5-5"),
        100_000,
        1_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
    );
    conditions.accepts_images = Some(accepts_images);
    store
        .save(
            key,
            &Durable {
                preset: Some("head".into()),
                compaction: Some((crate::preset::features("head").unwrap(), conditions)),
                baseline: Some(Arc::new(crate::summary::head::Baseline {
                    chosen_at_ms: Some(T - 1),
                    ..Default::default()
                })),
                ..Default::default()
            },
        )
        .unwrap();
}

fn fit_fixture() -> Fixture {
    let fixture = Fixture::new();
    let conn = fixture.context();
    conn.execute("DELETE FROM memories", []).unwrap();
    for (id, level, owner, text) in [
        (1, "project", PROJECT, "scope ".repeat(6000)),
        (2, "project", PROJECT, "retry ".repeat(6000)),
        (3, "project", PROJECT, "Small fact".into()),
        (
            4,
            "project",
            PROJECT,
            "Do not open the production database".into(),
        ),
        (5, "project", PROJECT, "Expired fact".into()),
        (6, "project", PROJECT, "Old fact".into()),
        (7, "workspace", WORKSPACE, "A workspace fact".into()),
        (8, "global", "self", "A global fact".into()),
    ] {
        insert(&conn, id, level, owner, "CONSTRAINTS", &text, T);
        if matches!(id, 2 | 3 | 4 | 6) {
            conn.execute(
                "UPDATE memories SET mural_cue=?2,mural_cue_hash=?3 WHERE id=?1",
                params![id, format!("Cue {id}"), crate::mural::content_hash(&text)],
            )
            .unwrap();
        }
    }
    conn.execute_batch(&format!(
        "UPDATE memories SET importance=100 WHERE id=1;
         UPDATE memories SET importance=90 WHERE id=2;
         UPDATE memories SET safety_critical=1, status='permanent' WHERE id=4;
         UPDATE memories SET expires_at={T} WHERE id=5;
         UPDATE memories SET overrides_memory_id=6 WHERE id=3;"
    ))
    .unwrap();
    let store_path = fixture.dir.path().join("sessions.db");
    let sql = Connection::open(&store_path).unwrap();
    sql.execute(
        "UPDATE memory_contexts SET context=?1 WHERE session IN ('s','s-worker','s-reader')",
        [serde_json::to_string(&context(PROJECT)).unwrap()],
    )
    .unwrap();
    let store = Store::open(&store_path).unwrap();
    save_head(&store, true);
    fixture
}

async fn app(fixture: &Fixture, settings: Settings) -> AppRead {
    let reader = AppRead::new(
        Some(fixture.dir.path().join("sessions.db")),
        Some(fixture.dir.path().join("context.db")),
    );
    attach(&reader, settings);
    reader.session_seen(
        &head(),
        &crate::route::Project {
            id: PROJECT.into(),
            root: fixture.dir.path().display().to_string(),
        },
        "head",
    );
    reader.fit_probe(Some(T as u64)).await;
    reader
}

fn attach(reader: &AppRead, settings: Settings) {
    reader.attach(sessions::Attachment {
        config: Arc::new(settings.into()),
        dreamer: None,
        gate: Arc::default(),
    });
}

async fn fit(reader: &AppRead, request: Value) -> Result<Value, Refusal> {
    reader.read(fit::METHOD, request).await
}

async fn answer(reader: &AppRead, request: Value) -> Value {
    answer_when_ready(reader, request).await
}

/// Ask as an app does when the first count of a large project outlasts the
/// read's deadline: a `transient` refusal means the count is still running, so
/// ask again. The count goes on between asks, so a slow machine needs more
/// asks, never a different answer. Any other refusal fails the test.
async fn answer_when_ready(reader: &AppRead, request: Value) -> Value {
    fit_when_ready(reader, request).await.unwrap()
}

async fn fit_when_ready(reader: &AppRead, request: Value) -> Result<Value, Refusal> {
    for _ in 0..100 {
        match fit(reader, request.clone()).await {
            Err(refusal) if refusal == fit::pending() => continue,
            answer => return answer,
        }
    }
    panic!("the count did not finish in 100 asks");
}

/// Observe a single queued request when a retry could consume a one-shot
/// injected failure or change which caller is attached to a rank.
async fn fit_work(reader: &AppRead, request: Value) -> Result<Value, Refusal> {
    let (reply, _caller, answer) = fit::Reply::pair();
    reader.tx.send(Command::Fit(request, reply)).unwrap();
    answer.await.unwrap()
}

fn ids(value: &Value, state: &str) -> Vec<i64> {
    value["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["state"] == state)
        .map(|row| row["id"].as_i64().unwrap())
        .collect()
}

fn gate(probe: &Probe) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    hold(&probe.gate)
}

fn hold(
    slot: &std::sync::Mutex<Option<fit::HoldRank>>,
) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (begin, entered) = oneshot::channel();
    let (release, blocked) = mpsc::channel();
    assert!(slot.lock().unwrap().replace((begin, blocked)).is_none());
    (entered, release)
}

#[derive(Clone, Default)]
struct CountCalls(Arc<std::sync::atomic::AtomicUsize>);

impl CountCalls {
    fn unexpected(&self) -> ! {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("a memory fit read called the runner");
    }
}

impl RunnerClient for CountCalls {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        self.unexpected()
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.unexpected()
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        self.unexpected()
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        self.unexpected()
    }
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        self.unexpected()
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        self.unexpected()
    }
}

impl Router for CountCalls {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, RouteError> {
        self.unexpected()
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        self.unexpected()
    }
}

fn listening_stores(fixture: &Fixture) -> (crate::context_db::ContextDb, Store) {
    let dir = fixture.dir.path();
    let db = crate::context_db::ContextDb::open(&dir.join("context.db")).unwrap();
    let store = Store::open(&dir.join("sessions.db")).unwrap();
    let mut snapshot = crate::session::Session::app_sample_snapshot();
    snapshot.key = head();
    store.save_app_snapshot(&snapshot).unwrap();
    (db, store)
}

async fn cache_stats(reader: &AppRead) -> (usize, usize) {
    let (tx, rx) = oneshot::channel();
    reader.tx.send(Command::CacheStats(tx)).unwrap();
    rx.await.unwrap()
}

async fn publish_count(reader: &AppRead) -> u64 {
    let mut subscription = reader
        .watch(
            "fit-test".into(),
            json!({"projects":[PROJECT],"sessions":[head()]}),
        )
        .await
        .unwrap();
    let notice = subscription.recv().await.unwrap().unwrap();
    notice["cursor"]
        .as_str()
        .unwrap()
        .rsplit_once(':')
        .unwrap()
        .1
        .parse()
        .unwrap()
}

#[tokio::test]
async fn every_fit_form_leaves_both_stores_and_the_reader_unchanged() {
    let fixture = fit_fixture();
    let (db, store) = listening_stores(&fixture);
    let calls = CountCalls::default();
    let module = Module::new(calls.clone(), settings(), Some(db), Some(store));
    let reader = module.app_read();
    reader.fit_probe(Some(T as u64)).await;
    let files = || {
        [
            "sessions.db",
            "sessions.db-wal",
            "context.db",
            "context.db-wal",
        ]
        .map(|name| {
            let path = fixture.dir.path().join(name);
            match std::fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("{name}: {error}"),
            }
        })
    };
    let before = files();
    let publications = publish_count(reader).await;
    assert_eq!(cache_stats(reader).await, (0, 0));
    let mut next = None;
    for request in [
        json!({"project":PROJECT,"limit":1}),
        json!({"project":PROJECT,"session":head()}),
        json!({"project":PROJECT,"budget_tokens":20_000,"session":head()}),
        json!({"project":EMPTY}),
        unknown_project(),
        bad_budget(),
        worker_session(),
        foreign_session(),
    ] {
        let is_paged = request.get("limit").is_some();
        let response = module.app_request(fit::METHOD, request).await;
        if is_paged {
            let cursor = response.unwrap()["next"].clone();
            module
                .app_request(fit::METHOD, json!({"project":PROJECT,"cursor":cursor}))
                .await
                .unwrap();
            next = Some(cursor);
        }
        assert_eq!(files(), before);
        assert_eq!(cache_stats(reader).await, (0, 0));
        assert_eq!(publish_count(reader).await, publications);
        assert_eq!(calls.0.load(Ordering::SeqCst), 0);
    }
    let cursor = next.unwrap();
    let mut settings = settings();
    settings.memory_enabled = false;
    attach(reader, settings);
    assert_eq!(
        module
            .app_request(fit::METHOD, json!({"project":PROJECT,"session":head()}))
            .await
            .unwrap()["memory"],
        "off"
    );
    assert_eq!(
        module
            .app_request(fit::METHOD, json!({"project":PROJECT,"cursor":cursor}))
            .await
            .unwrap_err(),
        pages::bad_cursor()
    );
    assert_eq!(files(), before);
    assert_eq!(cache_stats(reader).await, (0, 0));
    assert_eq!(publish_count(reader).await, publications);
    assert_eq!(calls.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fit_reuses_the_app_gate_refusal_for_a_session_held_by_a_move() {
    use crate::agent_data::journal::{Journal, Moving, MovingState};
    let fixture = fit_fixture();
    let (db, store) = listening_stores(&fixture);
    let journal = Arc::new(Journal::in_memory());
    let key = head();
    journal
        .change(|entries| {
            entries
                .session_mut(&key.runner, &key.harness, &key.session)
                .moving = Some(Moving {
                cut: "fit-test-cut".into(),
                state: MovingState::Frozen,
            });
        })
        .unwrap();
    let module = Module::with_journal(
        CountCalls::default(),
        settings(),
        Some(db),
        Some(store),
        journal,
        false,
    );
    let expected = module
        .app_request("context.head", json!({"session":key}))
        .await
        .unwrap_err();
    assert_eq!(
        module
            .app_request(fit::METHOD, json!({"project":PROJECT,"session":key}))
            .await
            .unwrap_err(),
        expected
    );
    assert_eq!(
        module
            .app_read()
            .fit_probe(None)
            .await
            .builds
            .load(Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn a_large_candidate_is_skipped_before_a_smaller_shown_candidate() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let result = answer(&reader, json!({"project":PROJECT,"session":head()})).await;
    let rows = result["candidates"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [4, 1, 2, 3, 7, 8]
    );
    assert_eq!(ids(&result, "left_out"), [1]);
    assert_eq!(ids(&result, "on_mural"), [2]);
    assert_eq!(ids(&result, "shown"), [4, 3, 7, 8]);
    assert_eq!(
        result["counts"],
        json!({"shown":4,"left_out":1,"on_mural":1,"hidden":2})
    );
    let project_lines = rows
        .iter()
        .filter(|row| row["level"] == "project" && row["state"] == "shown")
        .map(|row| row["tokens"].as_u64().unwrap())
        .sum::<u64>();
    assert!(result["used_tokens"]["project"].as_u64().unwrap() > project_lines);
    assert_eq!(result["as_of_ms"], T);
    assert_eq!(result["current"], json!({"chosen_at_ms":T - 1}));
    assert_eq!(
        result["tokenizer"],
        json!({"kind":"exact","model":"anthropic/claude-opus-5-5"})
    );
    assert_eq!(result["limit"], json!({"source":"setting","tokens":500}));
    assert_eq!(
        result["pool"],
        json!({"total_tokens":4500,"profile_fixed_tokens":4000,"minimum_tokens":{"global":1406,"workspace":562,"project":1687},"updates_allowance_tokens":1125})
    );
}

#[tokio::test]
async fn a_held_rank_leaves_reads_and_activation_free_and_attaches_dragging_limits() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let (entered, release) = gate(&probe);
    let first = tokio::spawn({
        let reader = reader.clone();
        async move { answer(&reader, json!({"project":PROJECT,"budget_tokens":500})).await }
    });
    entered.await.unwrap();
    assert_eq!(reader.fit_stats().await, (0, 1, 0, 1));
    assert_eq!(
        reader
            .read("memories.stats", json!({"level":"project","owner":PROJECT}))
            .await
            .unwrap()["total"],
        6
    );
    reader.activate(&head()).await;
    assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
    let mut more = Vec::new();
    for tokens in 501..510 {
        let reader = reader.clone();
        more.push(tokio::spawn(async move {
            let result = answer(&reader, json!({"project":PROJECT,"budget_tokens":tokens})).await;
            assert_eq!(result["limit"]["tokens"], tokens);
        }));
    }
    drop(release);
    first.await.unwrap();
    for task in more {
        task.await.unwrap();
    }
    assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
    assert_eq!(reader.fit_stats().await, (1, 0, 0, 0));
}

#[cfg(feature = "managed-settings")]
#[tokio::test(start_paused = true)]
async fn a_pending_user_view_answers_not_ready_without_holding_the_mailbox() {
    use subc_client_rs::config::{ConfigStatus, ConfigView};

    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let dir = fixture.dir.path();
    let config = Arc::new(crate::config::Config::Files(
        crate::config::Loader::with_user_path(dir.join("unused.json")).managed(dir),
    ));
    reader.attach(sessions::Attachment {
        config: config.clone(),
        dreamer: None,
        gate: Arc::default(),
    });
    let params = json!({"project":PROJECT});
    let start = tokio::time::Instant::now();
    assert_eq!(
        fit_work(&reader, params.clone()).await.unwrap_err(),
        fit::pending()
    );
    assert_eq!(
        reader
            .read("memories.stats", json!({"level":"global"}))
            .await
            .unwrap()["total"],
        1
    );
    assert_eq!(
        fit_work(&reader, params.clone()).await.unwrap_err(),
        fit::pending()
    );
    assert_eq!(tokio::time::Instant::now(), start);
    let crate::config::Config::Files(loader) = &*config else {
        unreachable!()
    };
    loader
        .config_apply(&ConfigView::new(
            1,
            json!({"memory":{"injection_budget_tokens":733}}),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        ))
        .unwrap();
    assert_eq!(
        fit_work(&reader, params).await.unwrap()["limit"]["tokens"],
        733
    );
}

#[cfg(feature = "managed-settings")]
#[tokio::test(start_paused = true)]
async fn a_silent_user_view_reaches_the_base_default_deadline_without_waiting() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let dir = fixture.dir.path();
    let blank = crate::config::Loader::with_user_path(dir.join("unused.json"));
    let default_budget = blank.resolve(None, "", 0).memory_budget_tokens;
    let config = Arc::new(crate::config::Config::Files(blank.managed(dir)));
    reader.attach(sessions::Attachment {
        config: config.clone(),
        dreamer: None,
        gate: Arc::default(),
    });
    let params = json!({"project":PROJECT});
    assert_eq!(
        fit_work(&reader, params.clone()).await.unwrap_err(),
        fit::pending()
    );
    tokio::time::advance(std::time::Duration::from_millis(4_999)).await;
    assert_eq!(
        fit_work(&reader, params.clone()).await.unwrap_err(),
        fit::pending()
    );
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    assert_eq!(
        fit_work(&reader, params).await.unwrap()["limit"],
        json!({"tokens":default_budget,"source":"setting_without_project_folder"})
    );
    assert!(matches!(
        config.settings_source(),
        crate::config::SettingsSource::Defaults
    ));
}

#[tokio::test]
async fn a_change_from_each_owner_drops_the_rank_and_refuses_its_cursor() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let mut first = answer(&reader, json!({"project":PROJECT,"limit":1})).await;
    for (i, change) in [
        Change::project_memories(PROJECT),
        Change::Memories {
            level: "workspace".into(),
            owner: WORKSPACE.into(),
        },
        Change::global_memories(),
    ]
    .into_iter()
    .enumerate()
    {
        fixture
            .context()
            .execute(
                "UPDATE memories SET importance=91 WHERE id=?1",
                [[3, 7, 8][i]],
            )
            .unwrap();
        reader.notifier().changed(change);
        assert_eq!(reader.fit_stats().await, (0, 0, 0, 0));
        let error = fit_when_ready(
            &reader,
            json!({"project":PROJECT,"cursor":first["next"],"limit":1}),
        )
        .await
        .unwrap_err();
        assert_eq!(error, pages::bad_cursor());
        first = answer(&reader, json!({"project":PROJECT,"limit":1})).await;
        assert_eq!(probe.builds.load(Ordering::SeqCst), i + 2);
    }
}

#[tokio::test]
async fn every_candidate_occurs_on_exactly_one_of_the_pages() {
    let fixture = fit_fixture();
    let mut conn = fixture.context();
    let tx = conn.transaction().unwrap();
    tx.execute("DELETE FROM memories", []).unwrap();
    for id in 1..=5_000 {
        insert(
            &tx,
            id,
            "project",
            PROJECT,
            "CONSTRAINTS",
            &format!("Memory {id}"),
            T,
        );
    }
    tx.commit().unwrap();
    let reader = app(&fixture, settings()).await;
    let mut request = json!({"project":PROJECT});
    let mut all = Vec::new();
    let mut header = None;
    loop {
        let mut result = answer(&reader, request.clone()).await;
        let rows = result
            .as_object_mut()
            .unwrap()
            .remove("candidates")
            .unwrap();
        assert!(!rows.as_array().unwrap().is_empty());
        all.extend(
            rows.as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_i64().unwrap()),
        );
        let next = result.as_object_mut().unwrap().remove("next").unwrap();
        assert_eq!(&result, header.get_or_insert_with(|| result.clone()));
        if next.is_null() {
            break;
        }
        assert!(all.len() < 5_000);
        request["cursor"] = next;
    }
    assert_eq!(all, (1..=5_000).collect::<Vec<_>>());
}

#[tokio::test]
async fn fit_keeps_only_two_rankings_and_a_dropped_page_cannot_restart_one() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let first = answer(&reader, json!({"project":PROJECT,"limit":1})).await;
    answer(&reader, json!({"project":PROJECT,"session":head()})).await;
    answer(&reader, json!({"project":EMPTY})).await;
    assert_eq!(reader.fit_stats().await, (2, 0, 0, 0));
    assert_eq!(
        fit_when_ready(&reader, json!({"project":PROJECT,"cursor":first["next"]}))
            .await
            .unwrap_err(),
        pages::bad_cursor()
    );
    assert_eq!(
        reader.fit_probe(None).await.builds.load(Ordering::SeqCst),
        3
    );
}

#[tokio::test]
async fn fit_reports_why_it_used_an_estimate_and_why_the_folder_setting_is_missing() {
    let fixture = fit_fixture();
    let dir = fixture.dir.path();
    let reader = AppRead::new(Some(dir.join("sessions.db")), Some(dir.join("context.db")));
    attach(&reader, settings());
    reader.fit_probe(Some(T as u64)).await;
    let request = json!({"project":PROJECT});
    let result = answer(&reader, request.clone()).await;
    assert_eq!(result["tokenizer"], json!({"kind":"estimate","model":null}));
    assert_eq!(result["current"], Value::Null);
    assert_eq!(result["mural"], "model_unknown");
    assert_eq!(
        result["limit"],
        json!({"tokens":500,"source":"setting_without_project_folder"})
    );
    let mut off = settings();
    off.memory_enabled = false;
    attach(&reader, off);
    let result = answer(&reader, request).await;
    assert_eq!(result["memory"], "off");
    assert_eq!(result["mural"], "off");
    assert_eq!(result["candidates"], json!([]));
    assert_eq!(
        result["counts"],
        json!({"shown":0,"on_mural":0,"left_out":0,"hidden":0})
    );
    assert_eq!(
        reader.fit_probe(None).await.builds.load(Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn fit_refuses_a_bad_page_limit_or_cursor() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    assert_eq!(
        fit_when_ready(&reader, json!({"project":PROJECT,"limit":201}))
            .await
            .unwrap_err(),
        invalid("limit")
    );
    assert_eq!(
        fit_when_ready(&reader, json!({"project":PROJECT,"cursor":123}))
            .await
            .unwrap_err(),
        pages::bad_cursor()
    );
    let first = answer(&reader, json!({"project":PROJECT,"limit":1})).await;
    assert_eq!(
        fit_when_ready(
            &reader,
            json!({"project":PROJECT,"budget_tokens":20_000,"cursor":first["next"]})
        )
        .await
        .unwrap_err(),
        pages::bad_cursor()
    );
}

fn bad_budget() -> Value {
    json!({"project":PROJECT,"budget_tokens":499})
}
fn unknown_project() -> Value {
    json!({"project":"absent"})
}
fn foreign_session() -> Value {
    json!({"project":EMPTY,"session":head()})
}
fn worker_session() -> Value {
    json!({"project":PROJECT,"session":worker()})
}

#[tokio::test]
async fn fit_refuses_an_unknown_project() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    assert_eq!(
        fit_when_ready(&reader, unknown_project())
            .await
            .unwrap_err(),
        Refusal::new(
            "project_unknown",
            "No session of this project has been set up with Magic Context.",
            Some(json!({"causes":[{"code":"project_without_chats", "group":"not_found"}]}))
        )
    );
}

#[tokio::test]
async fn fit_refuses_out_of_range_and_noninteger_budgets() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    for tokens in [
        json!(499),
        json!(4_294_967_296_u64),
        json!(500.2),
        json!("500"),
        Value::Null,
    ] {
        assert_eq!(
            fit_when_ready(&reader, json!({"project":PROJECT,"budget_tokens":tokens}))
                .await
                .unwrap_err(),
            invalid("budget_tokens")
        );
    }
}

#[tokio::test]
async fn fit_refuses_a_session_of_another_project() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    assert_eq!(
        fit_when_ready(&reader, foreign_session())
            .await
            .unwrap_err(),
        invalid("session")
    );
}

#[tokio::test]
async fn fit_refuses_worker_reader_and_unknown_sessions() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    assert_eq!(
        fit_when_ready(&reader, worker_session()).await.unwrap_err(),
        invalid("session")
    );
    let reader_key = SessionRef::new("thalamus-harness", "pi", "s-reader");
    assert_eq!(
        fit_when_ready(&reader, json!({"project":PROJECT,"session":reader_key}))
            .await
            .unwrap_err(),
        invalid("session")
    );
    let unknown = SessionRef::new("thalamus-harness", "opencode2", "s-unknown");
    assert_eq!(
        fit_when_ready(&reader, json!({"project":PROJECT,"session":unknown}))
            .await
            .unwrap_err(),
        Refusal::new(
            "session_not_found",
            "No session matches the reference.",
            Some(json!({"causes":[{"code":"chat_unknown", "group":"not_found"}]}))
        )
    );
}

fn unreadable_memory_store() -> Refusal {
    Refusal::new(
        "store_unavailable",
        "The memory store could not be read.",
        Some(json!({"causes":[{"code":"memories_unreadable", "group":"disk"}]})),
    )
}

// Windows refuses to rename a store file that a connection holds open, so a
// running module's store cannot be replaced this way there.
#[cfg(unix)]
#[tokio::test]
async fn fit_refuses_a_replaced_store_even_with_a_kept_rank() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let params = json!({"project":PROJECT});
    answer(&reader, params.clone()).await;
    let dir = fixture.dir.path();
    std::fs::rename(dir.join("context.db"), dir.join("old.db")).unwrap();
    assert_eq!(
        fit_when_ready(&reader, params.clone()).await.unwrap_err(),
        unreadable_memory_store()
    );
    std::fs::copy(dir.join("old.db"), dir.join("context.db")).unwrap();
    assert_eq!(
        fit_when_ready(&reader, params).await.unwrap_err(),
        unreadable_memory_store()
    );
}

async fn timeout_sample(reader: &AppRead, request: Value) -> (Refusal, mpsc::Sender<()>) {
    let probe = reader.fit_probe(None).await;
    let (entered, release) = gate(&probe);
    let work = tokio::spawn({
        let reader = reader.clone();
        async move { fit(&reader, request).await }
    });
    entered.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(APP_READ_DEADLINE).await;
    let error = work.await.unwrap().unwrap_err();
    tokio::time::resume();
    (error, release)
}

#[tokio::test]
async fn a_deadline_refuses_with_retry_time_without_canceling_the_rank() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let request = json!({"project":PROJECT});
    let (error, release) = timeout_sample(&reader, request.clone()).await;
    assert_eq!(
        serde_json::to_string(&error).unwrap(),
        r#"{"code":"transient","message":"The memory selection is not ready yet. Try again in a moment.","detail":{"class":"transient","retry_after_ms":2000}}"#
    );
    drop(release);
    answer(&reader, request).await;
    assert_eq!(
        reader.fit_probe(None).await.builds.load(Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn dropping_a_caller_releases_its_channel_and_leaves_no_rank() {
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    let probe = reader.fit_probe(None).await;
    let (entered, release) = gate(&probe);
    let work = tokio::spawn({
        let reader = reader.clone();
        async move { fit_work(&reader, json!({"project":PROJECT})).await }
    });
    entered.await.unwrap();
    work.abort();
    assert!(work.await.unwrap_err().is_cancelled());
    let (done, finished) = oneshot::channel();
    *probe.rank_done.lock().unwrap() = Some(done);
    assert_eq!(reader.fit_stats().await, (0, 1, 0, 0));
    drop(release);
    finished.await.unwrap();
    assert_eq!(reader.fit_stats().await, (0, 0, 0, 0));
    assert_eq!(probe.builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn samples_v35() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let mut samples = super::tests::tagged_json_samples(&testdata.join("mc-app-read-samples-v34"));
    let mut record = |name: &str, params: Value, response: Result<Value, Refusal>| {
        let name = format!("memories-fit-{name}");
        let response = match response {
            Ok(result) => json!({"result":result}),
            Err(error) => json!({"error":super::tests::without_read_causes(json!(error))}),
        };
        let sample = json!({"name":name,"request":{"method":fit::METHOD,"params":params},"response":response});
        let bytes = format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes();
        assert!(samples.insert(format!("{name}.json"), bytes).is_none());
    };
    let fixture = fit_fixture();
    let reader = app(&fixture, settings()).await;
    for (name, request) in [
        ("project-limit", json!({"project":PROJECT,"session":head()})),
        (
            "override",
            json!({"project":PROJECT,"session":head(),"budget_tokens":20_000}),
        ),
        ("estimate", json!({"project":PROJECT})),
        ("unknown-project", unknown_project()),
        ("invalid-budget", bad_budget()),
        ("foreign-session", foreign_session()),
        ("worker-session", worker_session()),
    ] {
        record(
            name,
            request.clone(),
            fit_when_ready(&reader, request).await,
        );
    }
    let request = json!({"project":PROJECT,"session":head(),"limit":3});
    let first = answer(&reader, request.clone()).await;
    let mut after = request.clone();
    after["cursor"] = first["next"].clone();
    let page2 = answer(&reader, after.clone()).await;
    assert!(page2["next"].is_null());
    record("page-1", request, Ok(first));
    record("page-2", after.clone(), Ok(page2));
    fixture
        .context()
        .execute("UPDATE memories SET importance=91 WHERE id=2", [])
        .unwrap();
    reader.notifier().changed(Change::project_memories(PROJECT));
    record(
        "stale-cursor",
        after.clone(),
        fit_when_ready(&reader, after).await,
    );

    fixture
        .context()
        .execute("DELETE FROM memories WHERE level='global'", [])
        .unwrap();
    reader.notifier().changed(Change::global_memories());
    let empty = json!({"project":EMPTY});
    record("empty", empty.clone(), fit_when_ready(&reader, empty).await);
    let request = json!({"project":PROJECT,"session":head()});
    let store = Store::open(&fixture.dir.path().join("sessions.db")).unwrap();
    save_head(&store, false);
    drop(store);
    record(
        "model-without-images",
        request.clone(),
        fit_when_ready(&reader, request.clone()).await,
    );
    let mut off = settings();
    off.memory_enabled = false;
    attach(&reader, off);
    record(
        "memory-off",
        request.clone(),
        fit_when_ready(&reader, request).await,
    );

    let retry_reader = app(&fixture, settings()).await;
    let request = json!({"project":PROJECT});
    let (error, release) = timeout_sample(&retry_reader, request.clone()).await;
    drop(release);
    record("not-ready", request, Err(error));
    super::tests::check_tagged_samples(&testdata, "v35", samples);
}
