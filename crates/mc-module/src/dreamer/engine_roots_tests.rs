use super::*;
use crate::dreamer::checkout::tests::Repo;
use crate::dreamer::lease_double::SampleLeases;
use crate::dreamer::run::tests::{reading_client, Client};

const PROJECT: &str = "pj-registered-folders";
type Observed = Arc<Mutex<Vec<(&'static str, String)>>>;

struct Fixture {
    _scratch: tempfile::TempDir,
    _chat_repo: Repo,
    db: Arc<ContextDb>,
    engine: Arc<Engine>,
    profile: Arc<Profile>,
    settings: Settings,
    chat: String,
    calls: Observed,
}

struct RecordFolder(&'static str, Observed);

impl Task for RecordFolder {
    fn kind(&self) -> &'static str {
        self.0
    }

    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        let Owner::Project { root, .. } = context.owner else {
            panic!("a project task needs a folder");
        };
        self.1.lock().unwrap().push((self.0, root.clone()));
        Ok(Vec::new())
    }
}

impl Fixture {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let (chat_repo, chat) = repository();
        let db = Arc::new(ContextDb::create_for_tests(&scratch.path().join("context.db")).unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = crate::dreamer::tasks();
        for kind in ["verify", "classify-memories"] {
            tasks.retain(|task| task.kind() != kind);
            tasks.push(Box::new(RecordFolder(kind, calls.clone())));
        }
        let engine = Arc::new(Engine::for_process(tasks).with_leases(SampleLeases::granting()));
        let settings = Settings::default();
        let mut profile = crate::memory_profile::prompt_profile(None).unwrap();
        let declarations = profile.body["tasks"].as_array_mut().unwrap();
        // Current coding profiles use the keeper. Also exercise profiles
        // that still declare the older checkout readers.
        for kind in ["verify", "verify-broad", "map-memories"] {
            if !declarations.iter().any(|task| task["kind"] == kind) {
                declarations.push(json!({"id": format!("fixture:{kind}"), "kind": kind}));
            }
        }
        let profile = Arc::new(profile);
        engine.see_project(&db, PROJECT, &chat, profile.clone(), &settings, now_ms());
        Self {
            _scratch: scratch,
            _chat_repo: chat_repo,
            db,
            engine,
            profile,
            settings,
            chat,
            calls,
        }
    }

    async fn registry(&self, generation: u64, roots: &[(&str, bool)]) {
        let mut client = reading_client(&[], &[]);
        client.entorhinal = Some(json!({"result": {
            "generation": generation,
            "incarnation": "0123456789abcdef",
            "projects": [{
                "projectId": PROJECT,
                "rootless": roots.is_empty(),
                "roots": roots.iter().map(|(root, _)| root).collect::<Vec<_>>(),
                "rootRecords": roots.iter().map(|(root, approved)| json!({
                    "root": root, "approval": {"state": if *approved {"approved"} else {"unapproved"}},
                })).collect::<Vec<_>>(),
            }],
        }}));
        self.engine.refresh_registry_roots(&client).await;
    }

    fn task_id(&self, kind: &str) -> &str {
        self.profile.body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["kind"] == kind)
            .unwrap()["id"]
            .as_str()
            .unwrap()
    }

    fn save_due_only(&self, kind: &str) -> String {
        let task = self.task_id(kind);
        self.db.with_connection(|conn| conn.execute(
            "UPDATE dream_schedules SET next_due_at = CASE WHEN owner_id=?1 AND task=?2 THEN 1 ELSE ?3 END",
            rusqlite::params![PROJECT, task, now_ms() + 60_000],
        )).unwrap();
        task.to_owned()
    }

    async fn run_due(&self, kind: &str) -> (String, Option<String>) {
        self.run_due_with_client(kind, reading_client(&[], &[]))
            .await
    }

    async fn run_due_with_client(&self, kind: &str, client: Client) -> (String, Option<String>) {
        let task = self.save_due_only(kind);
        self.engine
            .tick(&self.db, &Arc::new(client), &self.settings, now_ms());
        self.idle().await;
        self.db
            .with_connection(|conn| {
                conn.query_row(
            "SELECT last_status, last_error FROM dream_schedules WHERE owner_id=?1 AND task=?2",
            [PROJECT, &task], |row| Ok((row.get(0)?, row.get(1)?)),
        )
            })
            .unwrap()
    }

    async fn idle(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !self.engine.is_idle_for_tests() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("maintenance run completed");
    }

    fn last_docs_run(&self) -> (String, Option<String>, Vec<Value>) {
        let (outcome, error, batches): (String, Option<String>, String) = self
            .db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT outcome, error, batches_json FROM dream_task_runs
             WHERE level='project' AND owner_id=?1 AND task=?2 AND ended_at IS NOT NULL
             ORDER BY id DESC LIMIT 1",
                    [PROJECT, self.task_id("maintain-docs")],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            })
            .unwrap();
        (outcome, error, serde_json::from_str(&batches).unwrap())
    }

    fn docs_outcomes(&self) -> Vec<(String, String)> {
        self.last_docs_run()
            .2
            .iter()
            .filter_map(|row| {
                Some((
                    row["root"].as_str()?.into(),
                    row["outcome"].as_str()?.into(),
                ))
            })
            .collect()
    }

    async fn app_last(&self, kind: &str) -> Value {
        let app =
            crate::app_read::AppRead::new(None, Some(self._scratch.path().join("context.db")));
        app.session_seen(
            &cortexkit_role_compaction::read::SessionRef::new("runner", "test", "session"),
            &crate::route::Project {
                id: PROJECT.into(),
                root: self.chat.clone(),
            },
            "head",
        );
        let response = app
            .read("dreamer.status", json!({"project": PROJECT}))
            .await
            .unwrap();
        response["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["task"] == self.task_id(kind))
            .unwrap()["last"]
            .clone()
    }
}

fn folder(path: &Path) -> String {
    path.canonicalize()
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap()
}

fn repository() -> (Repo, String) {
    let repo = Repo::on(
        "master",
        &[
            ("ARCHITECTURE.md", "# Repo architecture\n"),
            ("src/lib.rs", "// code\n"),
        ],
    );
    let path = folder(repo.path());
    (repo, path)
}

#[tokio::test]
async fn registered_roots_one_root_supplies_checkout_not_the_chat() {
    let fixture = Fixture::new();
    let (_repo, root) = repository();
    fixture.registry(1, &[(&root, true)]).await;
    assert_eq!(fixture.run_due("verify").await.0, "nothing_to_do");
    assert_eq!(*fixture.calls.lock().unwrap(), [("verify", root)]);
}

#[tokio::test]
async fn two_folder_skip_reaches_dreamer_status() {
    let fixture = Fixture::new();
    let (_a, a) = repository();
    let (_b, b) = repository();
    fixture.registry(1, &[(&a, true), (&b, true)]).await;
    assert_eq!(fixture.run_due("keeper").await.0, "skipped");

    let sentence = "Skipped because this project has two folders. Memory keeper works only for projects with one.";
    assert_eq!(
        fixture.app_last("keeper").await,
        json!({"status":"skipped", "error":sentence, "reason":sentence})
    );
}

#[tokio::test]
async fn docs_with_all_folders_skipped_settle_with_the_first_folders_reason() {
    let fixture = Fixture::new();
    let (_repo, present) = repository();
    let removed = tempfile::tempdir_in(&present).unwrap();
    let missing = folder(removed.path());
    // The registry orders folders by path, so the existing parent comes first.
    fixture
        .registry(1, &[(&missing, true), (&present, true)])
        .await;
    drop(removed);
    let mut client = reading_client(&[], &[]);
    client.providers.clear();

    let capture = crate::test_log::capture();
    let (scheduled, schedule_reason) = fixture.run_due_with_client("maintain-docs", client).await;
    let no_reader = "Skipped because this computer could not read the project's code.";
    let no_folder = "Skipped because the project's folder isn't on this computer.";
    assert_eq!(
        (scheduled.as_str(), schedule_reason.as_deref()),
        ("skipped", Some(no_reader))
    );
    let (outcome, run_reason, batches) = fixture.last_docs_run();
    assert_eq!(
        (outcome.as_str(), run_reason.as_deref()),
        ("skipped", Some(no_reader))
    );
    assert_eq!(
        batches,
        [
            json!({"root": present, "outcome": "skipped", "error": no_reader}),
            json!({"root": missing, "outcome": "skipped", "error": no_folder}),
        ]
    );
    assert_eq!(
        fixture.app_last("maintain-docs").await,
        json!({"status": "skipped", "error": no_reader, "reason": no_reader})
    );

    let logs = capture.text();
    let folder_events: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("docs maintenance ended for a registered folder"))
        .collect();
    assert_eq!(folder_events.len(), 2, "{logs}");
    for (root, diagnostic) in [
        (
            &present,
            "no code-reading tools: no module provides tool-provider/v1".to_owned(),
        ),
        (
            &missing,
            format!("the project folder {missing} is not on this machine"),
        ),
    ] {
        assert_eq!(capture.count(&diagnostic), 1, "{logs}");
        assert!(
            folder_events
                .iter()
                .any(|line| line.contains(&format!("root={root}")) && line.contains(&diagnostic)),
            "{logs}"
        );
    }
    assert!(
        !logs.contains("a task run was skipped"),
        "an aggregate skip must not log again: {logs}"
    );
}

#[tokio::test]
async fn docs_folder_with_a_pending_suggestion_elsewhere_is_skipped() {
    use crate::docs_proposals::{self, DocumentResult, NewProposal, SectionChange};

    let fixture = Fixture::new();
    let (suggestion_repo, suggestion_folder) = repository();
    let (_other_repo, other_folder) = repository();
    let base = std::fs::read_to_string(suggestion_repo.path().join("ARCHITECTURE.md")).unwrap();
    let suggestion = NewProposal {
        project: PROJECT.into(),
        run_id: None,
        // As the task stores it: git's spelling of the folder, which on
        // Windows isn't the canonical one.
        checkout: crate::dreamer::branches::main_checkout(Path::new(&suggestion_folder))
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap(),
        base_commit: suggestion_repo.git(&["rev-parse", "HEAD"]),
        created_at: now_ms(),
        documents: vec![DocumentResult {
            name: "ARCHITECTURE.md",
            result: Some(format!(
                "{base}\n## Design\nThe parser reads source files.\n"
            )),
            base: Some(base),
            diff: String::new(),
        }],
        changes: vec![SectionChange {
            file: "ARCHITECTURE.md".into(),
            action: "add".into(),
            heading: "## Design".into(),
            text: "The parser reads source files.".into(),
            reason: "Describe how the parser gets its input.".into(),
        }],
        dropped: Vec::new(),
    };
    let proposal_id = fixture
        .db
        .with_connection(|conn| -> rusqlite::Result<_> {
            let tx = conn.transaction()?;
            let stored = docs_proposals::insert(&tx, &suggestion)?;
            tx.commit()?;
            Ok(stored.id)
        })
        .unwrap();
    fixture
        .registry(1, &[(&suggestion_folder, true), (&other_folder, true)])
        .await;

    // The suggestion's own checkout has nothing new to do; only the
    // other checkout was prevented from running.
    assert_eq!(fixture.run_due("maintain-docs").await.0, "nothing_to_do");
    let (outcome, _, batches) = fixture.last_docs_run();
    assert_eq!(outcome, "nothing_to_do");
    assert_eq!(batches.len(), 2);
    let blocked = batches
        .iter()
        .find(|row| row["root"] == other_folder)
        .unwrap();
    assert_eq!(
        *blocked,
        json!({
            "root": other_folder,
            "outcome": "skipped",
            "error": "Skipped because a suggested documentation update for another folder is still pending.",
        })
    );
    let pending = fixture
        .db
        .with_connection(|conn| docs_proposals::pending_of(conn, PROJECT))
        .unwrap()
        .unwrap();
    assert_eq!(pending.id, proposal_id);
}

#[tokio::test]
async fn registered_roots_several_run_docs_per_root_but_skip_keeper_and_verify() {
    let fixture = Fixture::new();
    let (_a, a) = repository();
    let (_b, b) = repository();
    fixture.registry(1, &[(&a, true), (&b, true)]).await;
    for kind in [
        "keeper",
        "verify",
        "verify-broad",
        "map-memories",
        "refresh-primers",
    ] {
        let (status, reason) = fixture.run_due(kind).await;
        assert_eq!(status, "skipped", "{kind}");
        assert!(
            reason
                .unwrap()
                .starts_with("Skipped because this project has two folders."),
            "{kind}"
        );
        assert!(
            matches!(fixture.engine.run_now_check(&fixture.db, PROJECT, kind, now_ms()),
            Err(RunNowRefused::Evidence(reason)) if reason.contains("2 approved folders"))
        );
    }
    assert!(fixture.calls.lock().unwrap().is_empty());
    assert_eq!(fixture.run_due("maintain-docs").await.0, "nothing_to_do");
    let task = fixture.save_due_only("maintain-docs");
    fixture
        .db
        .with_connection(|conn| {
            let first = tasks::maintain_docs::stored_commit(conn, PROJECT, &task, &a)?;
            let second = tasks::maintain_docs::stored_commit(conn, PROJECT, &task, &b)?;
            assert!(
                first.is_some() && second.is_some(),
                "both folders need independent watermarks"
            );
            Ok::<(), rusqlite::Error>(())
        })
        .unwrap();
    let mut expected = vec![(a, "nothing_to_do".into()), (b, "nothing_to_do".into())];
    expected.sort();
    assert_eq!(fixture.docs_outcomes(), expected);

    fixture
        .engine
        .run_now(
            &fixture.db,
            &Arc::new(reading_client(&[], &[])),
            &fixture.settings,
            PROJECT,
            "maintain-docs",
            None,
        )
        .unwrap();
    fixture.idle().await;
    assert_eq!(fixture.docs_outcomes(), expected);
}

#[tokio::test]
async fn registered_roots_none_skip_checkout_work() {
    let fixture = Fixture::new();
    fixture.registry(1, &[]).await;
    for kind in ["verify", "maintain-docs"] {
        let (status, reason) = fixture.run_due(kind).await;
        assert_eq!(status, "skipped");
        assert_eq!(
            reason.as_deref(),
            Some("Skipped because this project has no approved folder.")
        );
    }
}

#[tokio::test]
async fn registered_roots_ignore_unapproved_entries() {
    let fixture = Fixture::new();
    let (_approved, approved) = repository();
    let (_unapproved, unapproved) = repository();
    fixture
        .registry(5, &[(&unapproved, false), (&approved, true)])
        .await;
    assert_eq!(fixture.run_due("verify").await.0, "nothing_to_do");
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        [("verify", approved.clone())]
    );
    assert_eq!(fixture.run_due("maintain-docs").await.0, "nothing_to_do");
    assert_eq!(
        fixture.docs_outcomes(),
        [(approved, "nothing_to_do".into())]
    );
}

#[tokio::test]
async fn registered_roots_unavailable_discard_the_old_answer_but_keep_no_code_work() {
    let fixture = Fixture::new();
    let (_repo, root) = repository();
    fixture.registry(5, &[(&root, true)]).await;
    fixture
        .engine
        .refresh_registry_roots(&Client::new(&[], &[]))
        .await;
    for kind in ["verify", "maintain-docs"] {
        let (status, reason) = fixture.run_due(kind).await;
        assert_eq!(status, "skipped");
        assert_eq!(
            reason.as_deref(),
            Some("Skipped because the list of project folders could not be read.")
        );
    }
    assert_eq!(
        fixture.run_due("classify-memories").await.0,
        "nothing_to_do"
    );
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        [("classify-memories", fixture.chat)]
    );
}

#[tokio::test]
async fn registered_roots_next_generation_moves_work_without_new_chats() {
    let fixture = Fixture::new();
    let (_a, a) = repository();
    let (_b, b) = repository();
    fixture.registry(1, &[(&a, true)]).await;
    assert_eq!(fixture.run_due("verify").await.0, "nothing_to_do");
    fixture.registry(2, &[(&b, true)]).await;
    assert_eq!(fixture.run_due("verify").await.0, "nothing_to_do");
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        [("verify", a), ("verify", b)]
    );
}
