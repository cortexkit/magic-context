use super::*;

use crate::client::{Child, ClientError};
use crate::embedding::{
    circuit_tests::{without_auto_advance, Endpoint},
    synapse::Refusal,
    Provider,
};
use crate::ports_joined_tests::synapse::{lanes, Fake, DEFAULT_MODEL};
use cortexkit_role_compaction::{
    read::{ReadPage, ReadRequest},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::ModelRef,
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use rusqlite::params;
use serde_json::json;
use std::sync::atomic::Ordering;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::advance;

const PROJECT: &str = "dir:with-history";
const PAIRED: &str = "fed:0123456789abcdef0123456789abcdef:synapse";

#[derive(Clone, Copy)]
enum Reply {
    Refuse,
    Hold,
}

struct Engine {
    fake: Arc<Fake>,
    // The test changes the next batch without changing search's answer.
    reply: Mutex<Option<Reply>>,
    arrivals: Mutex<Vec<String>>,
    served: Mutex<Vec<String>>,
    slot: Semaphore,
    release: Semaphore,
}

struct Client(Arc<Engine>);

impl RunnerClient for Client {
    async fn read(&self, key: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        self.0.fake.read(key, request).await
    }

    async fn apply_view(
        &self,
        key: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.0.fake.apply_view(key, request).await
    }

    async fn applied_view(&self, key: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        self.0.fake.applied_view(key).await
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("upkeep does not send chat requests")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("upkeep does not start child chats")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!("upkeep has no child chats")
    }

    async fn synapse_embedding_call(
        &self,
        module: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Refusal> {
        assert!(matches!(module, "synapse" | PAIRED));
        if !matches!(method, "embed.query" | "embed.batch") {
            return self
                .0
                .fake
                .synapse_embedding_call("synapse", method, params, timeout)
                .await;
        }
        self.0.arrivals.lock().unwrap().push(method.into());
        let _slot = self.0.slot.acquire().await.unwrap();
        self.0.served.lock().unwrap().push(method.into());
        if method == "embed.batch" {
            let reply = self.0.reply.lock().unwrap().take();
            match reply {
                Some(Reply::Refuse) => return Err(Refusal::new("invalid_request")),
                Some(Reply::Hold) => self.0.release.acquire().await.unwrap().forget(),
                None => {}
            }
        }
        let no_vectors = params["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["text"] == "never embeddable"));
        let mut reply = self
            .0
            .fake
            .synapse_embedding_call("synapse", method, params, timeout)
            .await?;
        if no_vectors {
            reply["result"]["vectors"] = json!([]);
        }
        Ok(reply)
    }
}

impl Router for Client {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!("upkeep does not route chat requests")
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {}
}

struct Fixture {
    module: Module<Client>,
    engine: Arc<Engine>,
    db: Arc<ContextDb>,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(provider: Option<Provider>, git: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let engine = Arc::new(Engine {
            fake: Fake::serving(lanes(DEFAULT_MODEL, [true, false, false, false])),
            reply: Mutex::default(),
            arrivals: Mutex::default(),
            served: Mutex::default(),
            slot: Semaphore::new(1),
            release: Semaphore::new(0),
        });
        let settings = Settings {
            embedding: provider,
            memory_enabled: true,
            git_commits_enabled: git,
            ..Settings::default()
        };
        let module = Module::new(Client(Arc::clone(&engine)), settings, Some(db), None);
        let db = module.inner.db.clone().unwrap();
        Self {
            module,
            engine,
            db,
            dir,
        }
    }

    fn local(git: bool) -> Self {
        Self::new(synapse("synapse"), git)
    }

    fn setup(&self, project: &str, chat: &str) {
        let route = Route {
            session: SessionRef::new("runner", "mock", chat),
            project: Some(crate::route::Project {
                id: project.into(),
                root: self.dir.path().display().to_string(),
            }),
            workdir: None,
            agent_id: None,
            paying_agent: None,
            chat_scope: None,
        };
        self.module
            .setup(
                route,
                SetupRequest::new(
                    "head",
                    ModelRef::new("test", "model"),
                    100_000,
                    1_000,
                    ProviderRules::new(SignedParts::None, EditCost::Suffix),
                    vec![],
                    1,
                ),
            )
            .unwrap();
    }

    fn add(&self, level: &str, owner: &str, total: usize) {
        self.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            {
                let mut insert = tx.prepare("INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash, status,
                    first_seen_at, created_at, updated_at, last_seen_at) VALUES (?1, ?2, 'swe:architecture', 'ARCHITECTURE', ?3, ?3, 'active', 1, 1, 1, 1)").unwrap();
                for index in 0..total {
                    insert.execute(params![level, owner, format!("{owner} fact {index}")]).unwrap();
                }
            }
            tx.commit().unwrap();
        });
    }

    fn vectors(&self, owner: &str) -> i64 {
        self.db.with_connection(|conn| conn.query_row(
            "SELECT COUNT(*) FROM memory_embeddings e JOIN memories m ON m.id=e.memory_id WHERE m.owner_id=?1",
            [owner], |row| row.get(0),
        ).unwrap())
    }

    async fn start(&self) -> JoinHandle<()> {
        let module = self.module.clone();
        let db = self.db.clone();
        let (entered, wait) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = entered.send(());
            module.upkeep_loop(db).await
        });
        wait.await.unwrap();
        task
    }

    fn calls(&self) -> usize {
        self.engine.arrivals.lock().unwrap().len()
    }
}

fn synapse(module: &str) -> Option<Provider> {
    Provider::from_tiers(
        &json!({"embedding": {"provider": "synapse", "module": module}}),
        &Value::Null,
        Path::new("unused"),
    )
}

async fn wait_for(expectation: &str, mut reached: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !reached() {
        // Only ends a test that hangs: the embedding calls take real time, and
        // on a busy build server a round needs far more than its usual second.
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "{expectation}"
        );
        // A tight loop of SQLite reads competes with the loopback HTTP
        // endpoint. Wait for real I/O without moving the upkeep clock.
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(2)))
            .await
            .unwrap();
    }
}

async fn step(seconds: u64) {
    advance(Duration::from_secs(seconds)).await;
    tokio::task::yield_now().await;
}

async fn stop(task: JoinHandle<()>) {
    let now = Instant::now();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        Instant::now(),
        now,
        "shutdown does not wait for a timer or provider"
    );
}

#[tokio::test]
async fn personal_upkeep_indexes_held_memories_with_its_own_credential() {
    use crate::config::{Config, Loader};
    use crate::personal::{projects, tests::Runner};
    use crate::ports_joined_tests::spend::{received, record};
    use crate::spend::test_support::{tracker, Answer, TestVault, EMBED, REFUSE_OVERALL};
    use crate::vault::Vault;

    const ACCOUNT: &str = "apikey:voyage";
    let endpoint = Endpoint::hanging().await;
    endpoint.respond(200, EMBED, false);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("user.jsonc");
    std::fs::write(
        &path,
        json!({"embedding": {"provider": "openai-compatible",
        "endpoint": endpoint.url, "model": "voyage-4", "api_key": format!("{{vault:{ACCOUNT}}}")}})
        .to_string(),
    )
    .unwrap();
    let reporter = crate::spend::Reporter::default();
    let mut budget = tracker(&reporter, [Answer::Reply(REFUSE_OVERALL)]);
    let mut reports = record(&reporter);
    let source = Arc::new(TestVault(Notify::new(), ACCOUNT));
    let vault = Vault::new(source.clone());
    let loader = Loader::with_user_path(path)
        .with_vault(vault.clone())
        .with_spend_reporter(reporter);
    vault.start();
    tokio::time::timeout(Duration::from_secs(2), source.0.notified())
        .await
        .unwrap();

    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let module = Module::new(Runner::default(), Config::Files(loader), Some(db), None);
    let db = module.inner.db.as_ref().unwrap();
    db.with_connection(|conn| projects::hold(conn, PROJECT))
        .unwrap();
    upkeep::test_support::add_memory(db, PROJECT, "The lakeside library opens at nine.", "active");
    let report = module
        .memory_round(db, PROJECT, dir.path().to_str().unwrap())
        .await;
    assert_eq!(report.embedded, 1);
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 1);
    assert!(matches!(
        budget.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let report = received(&mut reports).await;
    assert_eq!(report["params"]["account_ref"], ACCOUNT);
    assert_eq!(report["params"]["auth_selection"], ACCOUNT);
    assert!(report["params"].get("owner").is_none());
    assert!(report["params"].get("budget_request_id").is_none());
}

#[cfg(feature = "managed-settings")]
#[tokio::test]
async fn personal_upkeep_never_indexes_held_memories_at_a_managed_endpoint() {
    use crate::config::{Config, Loader};
    use crate::personal::{projects, tests::Runner};
    use crate::spend::test_support::EMBED;
    use subc_client_rs::config::{ConfigStatus, ConfigView};

    let endpoint = Endpoint::hanging().await;
    endpoint.respond(200, EMBED, false);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("user.jsonc");
    std::fs::write(&path, r#"{"embedding":{"provider":"off"}}"#).unwrap();
    let loader = Loader::with_user_path(path).managed_offline(dir.path());
    loader
        .config_apply(&ConfigView::new(
            1,
            json!({"embedding": {"provider": "openai-compatible",
        "endpoint": endpoint.url, "model": "voyage-4"}}),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        ))
        .unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let module = Module::new(Runner::default(), Config::Files(loader), Some(db), None);
    let db = module.inner.db.as_ref().unwrap();
    db.with_connection(|conn| projects::hold(conn, PROJECT))
        .unwrap();
    upkeep::test_support::add_memory(db, PROJECT, "The lakeside library opens at nine.", "active");
    let root = dir.path().to_str().unwrap();
    let held = module.memory_round(db, PROJECT, root).await;
    assert_eq!(held.embedded, 0);
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 0);

    let managed = "pj-managed";
    upkeep::test_support::add_memory(db, managed, "The team meeting starts at ten.", "active");
    let ordinary = module.memory_round(db, managed, root).await;
    assert_eq!(ordinary.embedded, 1);
    assert_eq!(endpoint.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn local_upkeep_drains_12000_memories_and_keeps_full_round_on_its_clock() {
    without_auto_advance("local upkeep catch-up", async {
        let logs = crate::test_log::capture();
        let f = Fixture::local(false);
        f.add("project", PROJECT, 12_000);
        f.add("workspace", "team", 5_001);
        f.setup(PROJECT, "main");
        f.setup("dir:other", "other");
        let task = f.start().await;
        step(30).await;
        wait_for("first round saves exactly 5,000 project memories", || {
            f.vectors(PROJECT) == 5_000
        })
        .await;
        assert_eq!(f.vectors("team"), 5_000);
        f.add("project", "dir:other", 1);

        step(9).await;
        assert_eq!(f.vectors(PROJECT), 5_000);
        step(1).await;
        wait_for("second round runs after ten seconds", || {
            f.vectors(PROJECT) == 10_000
        })
        .await;
        assert_eq!(f.vectors("team"), 5_001);
        step(10).await;
        wait_for("12,000 facts drain without another full interval", || {
            f.vectors(PROJECT) == 12_000
        })
        .await;
        assert_eq!(
            f.vectors("dir:other"),
            0,
            "short rounds skip projects with no reported backlog"
        );
        assert_eq!(
            logs.count(
                "ck-mc: vector catch-up started project=dir:with-history embedded_count=5000"
            ),
            1,
            "{}",
            logs.text()
        );
        assert_eq!(
            logs.count(
                "ck-mc: vector catch-up finished project=dir:with-history embedded_count=12000"
            ),
            1,
            "{}",
            logs.text()
        );

        upkeep::test_support::add_memory(&f.db, PROJECT, "a fact after catch-up", "active");
        step(879).await;
        assert_eq!(
            f.vectors(PROJECT),
            12_000,
            "the short cadence ends with the backlog"
        );
        step(1).await;
        wait_for(
            "full upkeep is still due fifteen minutes after the first round",
            || f.vectors(PROJECT) == 12_001 && f.vectors("dir:other") == 1,
        )
        .await;
        stop(task).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn own_http_and_paired_engine_upkeep_keep_the_full_interval() {
    without_auto_advance("remote providers' upkeep cadence", async {
        let logs = crate::test_log::capture();
        let (endpoint, _, inputs) = upkeep::test_support::endpoint().await;
        for (name, provider) in [
            ("paired", synapse(PAIRED)),
            ("HTTP", Some(Provider::for_test(&endpoint, "mock-embed"))),
        ] {
            let f = Fixture::new(provider, false);
            f.add("project", PROJECT, 12_000);
            f.setup(PROJECT, "initial");
            let task = f.start().await;
            step(30).await;
            wait_for(&format!("first full {name} round"), || {
                f.vectors(PROJECT) == 5_000
            })
            .await;

            f.add("project", "dir:late", 1);
            f.setup("dir:late", "late");
            step(10).await;
            assert_eq!(f.vectors(PROJECT), 5_000);
            step(889).await;
            assert_eq!(
                f.vectors("dir:late"),
                0,
                "Setup must not wake a remote provider"
            );
            assert_eq!(f.vectors(PROJECT), 5_000);
            step(1).await;
            wait_for(&format!("second full {name} round"), || {
                f.vectors(PROJECT) == 10_000 && f.vectors("dir:late") == 1
            })
            .await;
            step(899).await;
            assert_eq!(f.vectors(PROJECT), 10_000);
            step(1).await;
            wait_for(&format!("third full {name} round"), || {
                f.vectors(PROJECT) == 12_000
            })
            .await;
            stop(task).await;
        }
        assert_eq!(inputs.load(Ordering::SeqCst), 12_001);
        assert_eq!(
            logs.count("ck-mc: vector catch-up started"),
            0,
            "{}",
            logs.text()
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn local_upkeep_uses_the_full_cadence_after_refusal_timeout_or_missing_vector() {
    without_auto_advance("failed local batches", async {
        for failure in [Some(Reply::Refuse), Some(Reply::Hold), None] {
            let f = Fixture::local(false);
            if let Some(failure) = failure {
                f.add("project", PROJECT, 2);
                *f.engine.reply.lock().unwrap() = Some(failure);
            } else {
                upkeep::test_support::add_memory(&f.db, PROJECT, "never embeddable", "active");
            }
            f.setup(PROJECT, "initial");
            let task = f.start().await;
            step(30).await;
            wait_for("one failed or unusable batch", || f.calls() == 1).await;
            if matches!(failure, Some(Reply::Hold)) {
                let provider = f
                    .module
                    .inner
                    .config
                    .resolve(None, "", 0)
                    .embedding
                    .unwrap();
                let Provider::Synapse(local) = provider else {
                    unreachable!()
                };
                let timeout = local.fetch_timeout();
                advance(timeout).await;
                tokio::task::yield_now().await;
                wait_for("provider timed out without releasing its request", || {
                    f.engine.slot.available_permits() == 1
                })
                .await;
            }
            assert_eq!(f.vectors(PROJECT), 0);
            step(11).await;
            assert_eq!(f.calls(), 1, "no short retry after the batch failed");
            step(888).await;
            assert_eq!(f.calls(), 1);
            step(1).await;
            wait_for(
                "the full interval still tries the failed work again",
                || f.calls() == 2,
            )
            .await;
            stop(task).await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn first_setup_wakes_local_upkeep_and_boot_setups_share_one_round() {
    without_auto_advance("upkeep Setup wakes", async {
        let f = Fixture::local(false);
        upkeep::test_support::add_memory(&f.db, PROJECT, "never embeddable", "active");
        let task = f.start().await;
        for index in 0..50 {
            f.setup(PROJECT, &format!("startup-{index}"));
        }
        step(29).await;
        assert_eq!(f.calls(), 0, "Setup cannot break the boot quiet period");
        step(1).await;
        wait_for("one batch for fifty boot Setups", || f.calls() == 1).await;
        step(60).await;
        assert_eq!(f.calls(), 1, "the full round consumed the wake");

        let late = "dir:late";
        f.add("project", late, 1);
        f.setup(late, "late-1");
        step(0).await;
        step(2).await;
        f.setup(late, "late-2");
        step(2).await;
        assert_eq!(
            f.vectors(late),
            0,
            "allow Setups to join the wake for a few seconds"
        );
        step(1).await;
        wait_for(
            "the late project gets vectors within thirty seconds",
            || f.vectors(late) == 1,
        )
        .await;
        assert_eq!(f.calls(), 2);
        upkeep::test_support::add_memory(&f.db, late, "a fact after the first Setup", "active");
        f.setup(late, "late-3");
        step(10).await;
        assert_eq!(
            f.vectors(late),
            1,
            "another chat in the same project does not wake upkeep"
        );
        stop(task).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn vector_catch_up_does_not_run_git_or_the_full_round_housekeeping() {
    without_auto_advance("full maintenance during vector catch-up", async {
        let f = Fixture::local(true);
        f.add("project", PROJECT, 5_001);
        f.setup(PROJECT, "initial");
        let task = f.start().await;
        let swept = || f.db.with_connection(|conn| conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM git_sweep_coordinator WHERE project_path=?1 AND last_swept_at IS NOT NULL)", [PROJECT], |row| row.get::<_, bool>(0),
        ).unwrap());
        let review_live = || f.db.with_connection(|conn| conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM project_removal_reviews WHERE review_digest='due' AND groups_json IS NOT NULL)", [], |row| row.get::<_, bool>(0),
        ).unwrap());
        step(30).await;
        wait_for("first full round parks the directory's git sweep", swept).await;
        assert_eq!(f.vectors(PROJECT), 5_000);

        // Make both jobs due again, so an accidental full round during
        // catch-up cannot pass merely because a cooldown suppressed a write.
        f.db.with_connection(|conn| {
            conn.execute("DELETE FROM git_sweep_coordinator", []).unwrap();
            conn.execute("INSERT INTO project_removal_reviews (review_digest, project_id, expires_at_ms, groups_json, computer)
                VALUES ('due', ?1, ?2, '[]', 'local')", params![PROJECT, now_ms() - 1]).unwrap();
        });
        step(10).await;
        wait_for("catch-up finishes the outstanding vector", || f.vectors(PROJECT) == 5_001).await;
        assert!(!swept(), "catch-up must not claim the git sweep lease");
        assert!(review_live(), "catch-up must not sweep expired reviews");

        step(890).await;
        wait_for("the full round runs both jobs on their original cadence", || swept() && !review_live()).await;
        stop(task).await;
    }).await;
}

#[tokio::test(start_paused = true)]
async fn search_waits_for_at_most_the_in_flight_catch_up_batch() {
    without_auto_advance("a search during catch-up", async {
        let f = Fixture::local(false);
        f.add("project", PROJECT, 5_500);
        f.setup(PROJECT, "initial");
        let task = f.start().await;
        step(30).await;
        wait_for("the first round stops on its row budget", || {
            f.vectors(PROJECT) == 5_000
        })
        .await;

        let before = f.calls();
        *f.engine.reply.lock().unwrap() = Some(Reply::Hold);
        step(10).await;
        wait_for("a catch-up batch holds the engine", || f.calls() > before).await;
        let provider = f
            .module
            .inner
            .config
            .resolve(None, "", 0)
            .embedding
            .unwrap();
        let query = tokio::spawn(async move { provider.embed_search_query("my search").await });
        wait_for(
            "the query is submitted while the catch-up batch is still in flight",
            || f.calls() >= before + 2,
        )
        .await;
        assert_eq!(
            &f.engine.arrivals.lock().unwrap()[before..],
            ["embed.batch", "embed.query"]
        );
        assert_eq!(
            f.vectors(PROJECT),
            5_000,
            "the store connection is free while the request waits"
        );
        f.engine.release.add_permits(1);
        assert!(query.await.unwrap().is_some());
        wait_for("the rest of catch-up still runs", || {
            f.vectors(PROJECT) == 5_500
        })
        .await;
        assert_eq!(
            &f.engine.served.lock().unwrap()[before..before + 3],
            ["embed.batch", "embed.query", "embed.batch"]
        );
        stop(task).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancels_both_the_catch_up_pause_and_a_live_batch() {
    without_auto_advance("shutdown during catch-up", async {
        for in_flight in [false, true] {
            let f = Fixture::local(false);
            f.add("project", PROJECT, 5_010);
            f.setup(PROJECT, "initial");
            let task = f.start().await;
            step(30).await;
            wait_for("the budget leaves catch-up work", || {
                f.vectors(PROJECT) == 5_000
            })
            .await;
            let before = f.calls();
            if in_flight {
                *f.engine.reply.lock().unwrap() = Some(Reply::Hold);
                step(10).await;
                wait_for("a short round reached a pending request", || {
                    f.calls() > before
                })
                .await;
                assert_eq!(f.engine.slot.available_permits(), 0);
            }
            stop(task).await;
            assert_eq!(f.engine.slot.available_permits(), 1);
            step(900).await;
            assert_eq!(f.calls(), before + usize::from(in_flight));
            assert_eq!(f.vectors(PROJECT), 5_000);
        }
    })
    .await;
}

/// A round over two projects embeds the memories of both before the chats of
/// the first, workspace memories before all of them, and begins with the
/// project where somebody works now.
#[tokio::test(start_paused = true)]
async fn a_full_round_embeds_every_projects_memories_before_the_first_chat() {
    let f = Fixture::local(false);
    f.add("workspace", "team", 1);
    for (project, chat) in [("dir:a", "chat-a"), ("dir:b", "chat-b")] {
        f.add("project", project, 1);
        f.setup(project, chat);
        f.db.with_connection(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state(id, watermark_rowid, completed) VALUES (1, 0, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO compartments(session_id, harness, sequence, start_message, end_message, title, p1, content, created_at)
                 VALUES (?1, 'mock', 1, 1, 3, ?1, 'summary', 'summary', 1)",
                [chat],
            )
            .unwrap();
        });
    }
    let order = |first: &str| {
        let mut active = f.module.inner.active_projects.lock().unwrap();
        for (id, (_, seen)) in active.iter_mut() {
            *seen = now_ms() - i64::from(id != first) * 60_000;
        }
    };
    order("dir:b");
    let reports = f.module.run_upkeep().await;
    let texts: Vec<String> = f
        .engine
        .fake
        .params("embed.batch")
        .iter()
        .flat_map(|params| params["items"].as_array().unwrap().clone())
        .map(|item| item["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        texts,
        [
            "team fact 0",
            "dir:b fact 0",
            "dir:a fact 0",
            "chat-b\nsummary",
            "chat-a\nsummary",
        ]
    );
    // Both passes are in the one report of each project.
    for (id, report) in reports {
        assert_eq!(
            (report.memories_embedded, report.chunk_summaries_embedded),
            (1, 1),
            "{id}"
        );
    }
}
