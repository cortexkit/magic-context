use std::time::Duration;

use rusqlite::params;
use serde_json::json;

use crate::dreamer::checkout::tests::Repo;
use crate::dreamer::engine::{default_schedule, Engine, RunNowRefused, Settings};
use crate::dreamer::lease_double::SampleLeases;
use crate::dreamer::store::{self, OwnerKey};
use crate::dreamer::task::{Batch, Owner, Task, TaskContext};
use crate::store::PersonalNightlyChat;

use super::memory_context_recording::{Client, Fixture, Reply, PROJECT};
use super::*;

const DAY: i64 = 24 * 60 * 60_000;
const CLASSIFY: &str = "classify-memories";
const CLASSIFY_ID: &str = "swe:classify-memories";
const REVIEW: &str = "review-user-memories";
const REVIEW_ID: &str = "base:review-user-memories";
const CURATE_WORKSPACE: &str = "curate-workspace";
const CURATE_WORKSPACE_ID: &str = "swe:curate-workspace";

type Runs = Arc<Mutex<Vec<(&'static str, Owner)>>>;

// Let the real round claim and settle each slot without requiring a model.
struct RecordRun(&'static str, Runs);

impl Task for RecordRun {
    fn kind(&self) -> &'static str {
        self.0
    }

    fn global(&self) -> bool {
        self.0 == REVIEW
    }

    fn workspace(&self) -> bool {
        self.0 == CURATE_WORKSPACE
    }

    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        self.1.lock().unwrap().push((self.0, context.owner.clone()));
        Ok(Vec::new())
    }
}

struct Restart {
    fixture: Fixture,
    now: i64,
    settings: Settings,
    runs: Runs,
}

impl Restart {
    fn new() -> Self {
        Self {
            fixture: Fixture::new(Reply::NoPin),
            now: now_ms(),
            settings: Settings::default(),
            runs: Runs::default(),
        }
    }

    fn root(&self) -> &str {
        &self.fixture.route.project.as_ref().unwrap().root
    }

    fn registry(&self, projects: &[(&str, &[(&str, bool)])]) {
        let projects = projects.iter().map(|(id, folders)| {
            json!({"projectId": id, "rootless": folders.is_empty(),
                "rootRecords": folders.iter().map(|(root, approved)| json!({
                    "root": root, "approval": {"state": if *approved { "approved" } else { "unapproved" }},
                })).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>();
        self.fixture
            .registry(json!({"result": {"generation": 1, "projects": projects}}));
    }

    fn approve(&self) {
        self.registry(&[(PROJECT, &[(self.root(), true)])]);
    }

    fn engine(&self) -> Arc<Engine> {
        let tasks = [CLASSIFY, REVIEW, CURATE_WORKSPACE, "keeper"]
            .into_iter()
            .map(|kind| Box::new(RecordRun(kind, Arc::clone(&self.runs))) as Box<dyn Task>)
            .collect();
        Arc::new(Engine::for_process(tasks).with_leases(SampleLeases::granting()))
    }

    fn session(&self, db: &ContextDb, session: &str, project: &str, days_ago: i64) {
        db.with_connection(|conn| conn.execute(
            "INSERT INTO session_projects(session_id, harness, project_path, updated_at) VALUES (?1, 'mock', ?2, ?3)",
            params![session, project, self.now - days_ago * DAY],
        )).unwrap();
    }

    fn slot(&self, db: &ContextDb, owner: &OwnerKey, id: &str, schedule: &str, due: i64) {
        db.with_connection(|conn| {
            store::ensure_schedule(conn, owner, id, schedule, self.now)?;
            if !schedule.is_empty() {
                assert!(store::due_at(conn, owner, id, due)?);
            }
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
    }

    fn saved_work(&self, db: &ContextDb, due: i64) {
        self.session(db, &self.fixture.route.session.session, PROJECT, 1);
        self.slot(
            db,
            &OwnerKey::project(PROJECT),
            CLASSIFY_ID,
            default_schedule(CLASSIFY),
            due,
        );
    }

    async fn round(&self, module: &Module<Client>, engine: &Arc<Engine>, now: i64) {
        let db = module.context_store().unwrap();
        assert!(module.dreamer_round(db, engine, &self.settings, now).await);
        tokio::time::timeout(Duration::from_secs(120), async {
            while !engine.is_idle_for_tests() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("maintenance run completed");
    }

    fn project_runs(&self, project: &str, roots: &[&str]) {
        let expected: Vec<_> = roots
            .iter()
            .map(|root| {
                (
                    CLASSIFY,
                    Owner::Project {
                        id: project.to_owned(),
                        root: (*root).to_owned(),
                    },
                )
            })
            .collect();
        assert_eq!(*self.runs.lock().unwrap(), expected);
    }
}

fn next_due(db: &ContextDb) -> i64 {
    db.with_connection(|conn| store::schedule_of(conn, &OwnerKey::project(PROJECT), CLASSIFY_ID))
        .unwrap()
        .unwrap()
        .next_due_at
}

#[tokio::test]
async fn unreadable_chat_scopes_leave_managed_nightly_work_waiting() {
    const REFLECT: &str = "reflect-events";
    const REFLECT_ID: &str = "swe:reflect-patterns";
    let f = Restart::new();
    f.approve();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    f.session(db, "managed-yesterday", PROJECT, 1);
    f.slot(
        db,
        &OwnerKey::project(PROJECT),
        REFLECT_ID,
        default_schedule(REFLECT),
        f.now,
    );
    let engine = Arc::new(
        Engine::for_process(vec![Box::new(RecordRun(REFLECT, f.runs.clone()))])
            .with_leases(SampleLeases::granting()),
    );

    // Windows refuses to move a database that is open, so take away what the
    // read of the chats needs instead of the file.
    let store = rusqlite::Connection::open(f.fixture.dir.path().join("sessions.db")).unwrap();
    store
        .execute_batch("ALTER TABLE app_read_message_index RENAME TO away")
        .unwrap();
    assert!(module.personal_nightly_chats().await.is_none());
    assert!(!Box::pin(module.dreamer_round(db, &engine, &f.settings, f.now)).await);
    assert!(
        f.runs.lock().unwrap().is_empty(),
        "managed reflection ran without the chat exclusion"
    );
    let slot = db
        .with_connection(|conn| store::schedule_of(conn, &OwnerKey::project(PROJECT), REFLECT_ID))
        .unwrap()
        .unwrap();
    assert_eq!(slot.next_due_at, f.now);

    store
        .execute_batch("ALTER TABLE away RENAME TO app_read_message_index")
        .unwrap();
    f.round(&module, &engine, f.now).await;
    assert_eq!(
        f.runs
            .lock()
            .unwrap()
            .iter()
            .map(|(task, _)| *task)
            .collect::<Vec<_>>(),
        [REFLECT]
    );
}

#[tokio::test]
async fn damaged_chat_scopes_hold_only_their_own_project() {
    const PERSONAL: &str = "damaged-scope-project";
    let f = Restart::new();
    let other = f.fixture.dir.path().join("damaged-project");
    std::fs::create_dir(&other).unwrap();
    let other = other.to_str().unwrap();
    f.registry(&[(PROJECT, &[(f.root(), true)]), (PERSONAL, &[(other, true)])]);
    let mut reply = Reply::NoPin.project().unwrap();
    reply["result"]["project_id"] = json!(PERSONAL);
    f.fixture.folder_reply(other, Some(reply));

    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let store = module.serving_store().unwrap();
    let sessions = rusqlite::Connection::open(f.fixture.dir.path().join("sessions.db")).unwrap();
    let runner = crate::route::PERSONAL_OWNER;
    for (harness, chat, state) in [
        ("mock", "broken-project-chat", "not JSON"),
        ("pi", "same-id-in-another-harness", r#"{"chat_scope":7}"#),
    ] {
        let key = SessionRef::new(runner, harness, chat);
        store.save(&key, &crate::store::Durable::default()).unwrap();
        assert_eq!(
            sessions
                .execute(
                    "UPDATE sessions SET state=?4 WHERE runner=?1 AND harness=?2 AND session=?3",
                    params![runner, harness, chat, state],
                )
                .unwrap(),
            1
        );
    }
    let managed = SessionRef::new(runner, "mock", "managed-project-chat");
    store
        .save(&managed, &crate::store::Durable::default())
        .unwrap();
    f.session(db, &managed.session, PROJECT, 0);
    f.session(db, "same-id-in-another-harness", PROJECT, 0);
    f.session(db, "broken-project-chat", PERSONAL, 0);
    for project in [PROJECT, PERSONAL] {
        f.slot(
            db,
            &OwnerKey::project(project),
            CLASSIFY_ID,
            default_schedule(CLASSIFY),
            f.now,
        );
    }

    let chats = module.personal_nightly_chats().await.unwrap();
    assert_eq!(chats.len(), 2);
    assert!(chats
        .values()
        .all(|chat| matches!(chat, PersonalNightlyChat::Damaged)));
    assert_eq!(
        module
            .nightly_personal_projects_from(&chats, f.now)
            .unwrap(),
        std::collections::BTreeSet::from([PERSONAL.to_owned()]),
    );
    Box::pin(f.round(&module, &f.engine(), f.now)).await;
    f.project_runs(PROJECT, &[f.root()]);
    let held = db
        .with_connection(|conn| store::schedule_of(conn, &OwnerKey::project(PERSONAL), CLASSIFY_ID))
        .unwrap()
        .unwrap();
    assert_eq!(held.next_due_at, f.now);

    // The damaged chat's texts stay out, but a managed chat beside it is
    // enough for the project's nights.
    f.session(db, "managed-neighbor-of-broken-chat", PERSONAL, 0);
    assert_eq!(
        module.nightly_personal_projects_from(&chats, f.now),
        Some(Default::default())
    );
    let kept_out = Module::chat_source_reader(&module.inner, false)();
    assert!(kept_out
        .personal()
        .expect("the chats could be read")
        .contains(&("mock".into(), "broken-project-chat".into())));

    // A database that can't answer is no proof that a project is managed.
    db.with_connection(|conn| conn.execute_batch("ALTER TABLE session_projects RENAME TO gone"))
        .unwrap();
    assert_eq!(module.nightly_personal_projects_from(&chats, f.now), None);
}

#[tokio::test]
async fn yesterdays_projects_due_slot_runs_after_restart_without_a_chat() {
    let f = Restart::new();
    let prior = f.fixture.start();
    f.fixture.setup(&prior).await;
    f.saved_work(prior.context_store().unwrap(), f.now);
    drop(prior);

    f.approve();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    assert!(matches!(
        engine.run_now_check(db, PROJECT, CLASSIFY, f.now),
        Err(RunNowRefused::NotSeen)
    ));
    f.round(&module, &engine, f.now).await;
    f.project_runs(PROJECT, &[f.root()]);
    assert!(engine.run_now_check(db, PROJECT, CLASSIFY, f.now).is_ok());
    assert!(module.inner.session_projects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn personal_chat_recency_cannot_start_registered_project_work_after_restart() {
    use subc_protocol::scope::ScopeKind;
    let f = Restart::new();
    let prior = f.fixture.start();
    let db = prior.context_store().unwrap();
    f.session(db, "personal-yesterday", PROJECT, 1);
    f.slot(
        db,
        &OwnerKey::project(PROJECT),
        CLASSIFY_ID,
        default_schedule(CLASSIFY),
        f.now,
    );
    let key = SessionRef::new(crate::route::PERSONAL_OWNER, "mock", "personal-yesterday");
    let mut stamp = crate::personal::tests::stamp(ScopeKind::Head, Some(true));
    stamp.project_id = Some(PROJECT.into());
    prior
        .serving_store()
        .unwrap()
        .save(
            &key,
            &crate::store::Durable {
                chat_scope: Some(crate::route::ChatScope::from_stamp(&stamp)),
                ..Default::default()
            },
        )
        .unwrap();
    drop(prior);

    f.approve();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.round(&module, &engine, f.now).await;
    assert!(matches!(
        engine.run_now_check(db, PROJECT, CLASSIFY, f.now),
        Err(RunNowRefused::NotSeen)
    ));
    assert_eq!(next_due(db), f.now);
    f.project_runs(PROJECT, &[]);

    f.session(db, "managed-yesterday", PROJECT, 1);
    f.round(&module, &engine, f.now).await;
    f.project_runs(PROJECT, &[f.root()]);
    assert!(next_due(db) > f.now);
}

#[tokio::test]
async fn managed_round_ignores_personal_chat_saved_after_the_first_round() {
    let f = Restart::new();
    f.approve();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    Box::pin(f.round(&module, &engine, f.now)).await;

    // The registered project can share memories, so it has no database mark
    // telling the replica to keep its memories on this computer.
    let chat = "personal-after-first-round";
    let key = SessionRef::new(crate::route::PERSONAL_OWNER, "mock", chat);
    let mut stamp =
        crate::personal::tests::stamp(subc_protocol::scope::ScopeKind::Head, Some(true));
    stamp.project_id = Some(PROJECT.into());
    module
        .serving_store()
        .unwrap()
        .save(
            &key,
            &crate::store::Durable {
                chat_scope: Some(crate::route::ChatScope::from_stamp(&stamp)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        module
            .serving_store()
            .unwrap()
            .personal_nightly_chats()
            .unwrap()
            .get(&key)
            .and_then(|chat| match chat {
                PersonalNightlyChat::Identified { project, .. } => project.as_deref(),
                PersonalNightlyChat::Damaged => None,
            }),
        Some(PROJECT),
    );
    f.session(db, chat, PROJECT, 0);
    f.slot(
        db,
        &OwnerKey::project(PROJECT),
        CLASSIFY_ID,
        default_schedule(CLASSIFY),
        f.now,
    );

    Box::pin(f.round(&module, &engine, f.now)).await;
    f.project_runs(PROJECT, &[]);
    assert_eq!(next_due(db), f.now);
}

#[tokio::test]
async fn interrupted_occurrence_resumes_in_its_original_slot_without_a_chat() {
    let f = Restart::new();
    let prior = f.fixture.start();
    let original_slot = f.now - 60_000;
    let db = prior.context_store().unwrap();
    f.saved_work(db, original_slot);
    // Leave the run record a process would leave if it stopped after claiming the slot.
    let interrupted = db
        .with_connection(|conn| {
            let owner = OwnerKey::project(PROJECT);
            let slot = store::schedule_of(conn, &owner, CLASSIFY_ID)?.unwrap();
            assert!(store::lock(
                conn,
                &owner,
                "stopped",
                CLASSIFY_ID,
                original_slot,
                f.now - 1
            )?);
            crate::dreamer::restart_test_support::start_run(
                conn,
                &slot,
                CLASSIFY,
                "swe",
                original_slot,
                "stopped",
                i32::MAX as u32,
            )
        })
        .unwrap();
    drop(prior);

    f.approve();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.round(&module, &engine, f.now).await;
    let continuation = engine.run_now_check(db, PROJECT, CLASSIFY, f.now).unwrap();
    assert_eq!(continuation.retry, Some(interrupted));
    assert_eq!(continuation.due.next_due_at, f.now + 120_000);
    f.project_runs(PROJECT, &[]);
    f.round(&module, &engine, f.now + 120_000).await;
    f.project_runs(PROJECT, &[f.root()]);
    let outcomes: Vec<(i64, String)> = db
        .with_connection(|conn| {
            conn.prepare("SELECT id, outcome FROM dream_task_runs ORDER BY id")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap();
    assert_eq!(
        outcomes,
        [
            (interrupted, "interrupted".into()),
            (interrupted + 1, "nothing_to_do".into())
        ]
    );
}

#[tokio::test]
async fn recent_open_chats_admit_projects_but_old_and_closed_chats_do_not() {
    let mut f = Restart::new();
    f.settings.schedules.insert(REVIEW.into(), String::new());
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    for (project, days_ago) in [("stale", 15), (PROJECT, 13), ("closed", 1)] {
        f.session(db, project, project, days_ago);
        f.slot(
            db,
            &OwnerKey::project(project),
            CLASSIFY_ID,
            default_schedule(CLASSIFY),
            f.now,
        );
    }
    f.session(db, "older-chat-in-recent-project", PROJECT, 100);
    db.with_connection(|conn| conn.execute(
        "INSERT INTO retire_chats(session, agent_id, state, state_at) VALUES ('closed', 'retired', 'parked', ?1)",
        [f.now],
    )).unwrap();
    f.registry(&[
        ("stale", &[(f.root(), true)]),
        (PROJECT, &[(f.root(), true)]),
        ("closed", &[(f.root(), true)]),
    ]);

    f.round(&module, &engine, f.now).await;
    f.project_runs(PROJECT, &[f.root()]);
    assert_eq!(f.fixture.folder_reads(), [f.root()]);
    for id in ["stale", "closed"] {
        assert!(matches!(
            engine.run_now_check(db, id, CLASSIFY, f.now),
            Err(RunNowRefused::NotSeen)
        ));
    }
    let later = f.now + DAY * 2;
    f.slot(
        db,
        &OwnerKey::project(PROJECT),
        CLASSIFY_ID,
        default_schedule(CLASSIFY),
        later,
    );
    f.round(&module, &engine, later).await;
    // The later round still checks the pack and admits Run Now, even though
    // the stored timestamp no longer qualifies the project for discovery.
    assert!(engine.run_now_check(db, PROJECT, CLASSIFY, later).is_ok());
    assert_eq!(f.fixture.folder_reads(), [f.root(), f.root()]);
}

#[tokio::test]
async fn disabled_projects_and_projects_with_only_empty_schedules_are_not_learned() {
    let mut f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.settings.excluded_projects.insert(PROJECT.into());
    f.approve();
    f.round(&module, &engine, f.now).await;
    assert!(f.fixture.folder_reads().is_empty());
    f.project_runs(PROJECT, &[]);
    assert_eq!(next_due(db), f.now);

    f.settings.excluded_projects.clear();
    f.slot(db, &OwnerKey::project(PROJECT), CLASSIFY_ID, "", f.now);
    f.round(&module, &engine, f.now + 60_000).await;
    f.project_runs(PROJECT, &[]);
    assert!(f.fixture.folder_reads().is_empty());
    assert!(matches!(
        engine.run_now_check(db, PROJECT, CLASSIFY, f.now),
        Err(RunNowRefused::NotSeen)
    ));
}

#[tokio::test]
async fn unanswered_registry_leaves_the_slot_due_until_the_third_round() {
    let f = Restart::new();
    let prior = f.fixture.start();
    f.saved_work(prior.context_store().unwrap(), f.now);
    drop(prior);
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    for round in 0..2 {
        f.round(&module, &engine, f.now + round * 60_000).await;
        assert_eq!(
            next_due(db),
            f.now,
            "the first rounds must not skip the slot"
        );
        f.project_runs(PROJECT, &[]);
        assert_eq!(f.fixture.registry_reads(), (round + 1) as usize);
        assert!(f.fixture.folder_reads().is_empty());
    }
    f.approve();
    f.round(&module, &engine, f.now + 120_000).await;
    assert_eq!(f.fixture.registry_reads(), 3);
    f.project_runs(PROJECT, &[f.root()]);
}

#[tokio::test]
async fn unanswered_first_pack_read_is_not_a_refusal() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.approve();
    f.fixture.folder_reply(f.root(), None);
    f.round(&module, &engine, f.now).await;
    assert_eq!(f.fixture.folder_reads(), [f.root()]);
    assert_eq!(next_due(db), f.now);
    f.project_runs(PROJECT, &[]);

    f.fixture.clear_folder_reply(f.root());
    f.round(&module, &engine, f.now + 60_000).await;
    f.project_runs(PROJECT, &[f.root()]);
}

#[tokio::test]
async fn withdrawing_approval_stops_pack_reads_before_the_project_is_verified() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.approve();
    f.fixture.folder_reply(f.root(), None);
    f.round(&module, &engine, f.now).await;
    assert_eq!(f.fixture.folder_reads(), [f.root()]);

    f.registry(&[(PROJECT, &[(f.root(), false)])]);
    f.fixture.clear_folder_reply(f.root());
    f.round(&module, &engine, f.now + 60_000).await;
    assert_eq!(f.fixture.folder_reads(), [f.root()]);
    assert_eq!(next_due(db), f.now);
    f.project_runs(PROJECT, &[]);
}

#[tokio::test]
async fn an_unverified_folder_keeps_its_mismatches_until_the_registry_replaces_it() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.approve();
    let mut wrong = Reply::NoPin.project().unwrap();
    wrong["result"]["project_id"] = json!("another-project");
    f.fixture.folder_reply(f.root(), Some(wrong));
    f.round(&module, &engine, f.now).await;
    f.round(&module, &engine, f.now + 60_000).await;
    assert_eq!(
        module.inner.dreamer_folders.lock().unwrap().learned[PROJECT].mismatches,
        2,
        "picking the same approved folder again must not restart its mismatch count"
    );

    let replacement = f.fixture.dir.path().join("replacement");
    std::fs::create_dir(&replacement).unwrap();
    let replacement = replacement.to_str().unwrap();
    f.registry(&[(PROJECT, &[(f.root(), false), (replacement, true)])]);
    f.round(&module, &engine, f.now + 120_000).await;
    assert_eq!(f.fixture.folder_reads(), [f.root(), f.root(), replacement]);
    f.project_runs(PROJECT, &[replacement]);
}

#[tokio::test]
async fn a_discovered_project_uses_its_replacement_after_the_first_pack_read() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    let due = f.now + 60_000;
    f.saved_work(db, due);
    f.approve();
    f.round(&module, &engine, f.now).await;
    assert_eq!(f.fixture.folder_reads(), [f.root()]);
    assert_eq!(next_due(db), due);

    // Test an aged project without also making unrelated cron slots due.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE session_projects SET updated_at = ?1 WHERE project_path = ?2",
            params![f.now - DAY * 15, PROJECT],
        )
    })
    .unwrap();

    let replacement = f.fixture.dir.path().join("replacement");
    std::fs::create_dir(&replacement).unwrap();
    let replacement = replacement.to_str().unwrap();
    f.registry(&[(PROJECT, &[(f.root(), false), (replacement, true)])]);
    f.fixture.folder_reply(f.root(), None);
    f.round(&module, &engine, due).await;

    assert_eq!(f.fixture.registry_reads(), 2);
    assert_eq!(f.fixture.folder_reads(), [f.root(), replacement]);
    f.project_runs(PROJECT, &[replacement]);
}

#[tokio::test]
async fn a_chat_in_the_learned_folder_wins_over_the_next_registry_replacement() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    let due = f.now + 60_000;
    f.saved_work(db, due);
    f.approve();
    f.round(&module, &engine, f.now).await;
    f.fixture.setup(&module).await;

    let replacement = f.fixture.dir.path().join("replacement");
    std::fs::create_dir(&replacement).unwrap();
    f.registry(&[(
        PROJECT,
        &[(f.root(), false), (replacement.to_str().unwrap(), true)],
    )]);
    let before_round = f.fixture.folder_reads().len();
    f.round(&module, &engine, due).await;

    assert_eq!(f.fixture.registry_reads(), 2);
    assert_eq!(&f.fixture.folder_reads()[before_round..], [f.root()]);
    f.project_runs(PROJECT, &[f.root()]);
}

#[tokio::test]
async fn a_discovered_projects_answered_pack_makes_a_later_unanswered_read_a_refusal() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    let due = f.now + 60_000;
    f.saved_work(db, due);
    f.approve();
    f.round(&module, &engine, f.now).await;
    assert!(engine.run_now_check(db, PROJECT, CLASSIFY, f.now).is_ok());

    f.fixture.folder_reply(f.root(), None);
    f.round(&module, &engine, due).await;
    assert_eq!(f.fixture.folder_reads(), [f.root(); 2]);
    assert_ne!(next_due(db), due, "the known project's due slot is skipped");
    assert!(matches!(
        engine.run_now_check(db, PROJECT, CLASSIFY, due),
        Err(RunNowRefused::NotSeen)
    ));
    f.project_runs(PROJECT, &[]);
}

#[tokio::test]
async fn setup_in_the_same_folder_ends_registry_discovery() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.approve();
    f.fixture.folder_reply(f.root(), None);
    f.round(&module, &engine, f.now).await;
    assert_eq!(next_due(db), f.now);

    f.fixture.clear_folder_reply(f.root());
    f.fixture.setup(&module).await;
    f.fixture.folder_reply(f.root(), None);
    let before_round = f.fixture.folder_reads().len();
    f.round(&module, &engine, f.now + 60_000).await;
    assert_eq!(&f.fixture.folder_reads()[before_round..], [f.root()]);
    assert_ne!(
        next_due(db),
        f.now,
        "the chat's folder is no longer on trial"
    );
    f.project_runs(PROJECT, &[]);
}

#[tokio::test]
async fn a_registered_folder_that_has_changed_project_is_forgotten_after_three_mismatches() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.approve();
    let mut wrong = Reply::NoPin.project().unwrap();
    wrong["result"]["project_id"] = json!("another-project");
    f.fixture.folder_reply(f.root(), Some(wrong));
    for round in 0..3 {
        f.round(&module, &engine, f.now + round * 60_000).await;
        assert_eq!(f.fixture.folder_reads().len(), (round + 1) as usize);
        assert_eq!(next_due(db), f.now);
        f.project_runs(PROJECT, &[]);
    }
    f.round(&module, &engine, f.now + 180_000).await;
    assert_eq!(f.fixture.folder_reads(), [f.root(); 3]);
    assert_eq!(
        module.inner.dreamer_folders.lock().unwrap().forgotten[PROJECT],
        f.root()
    );
}

#[tokio::test]
async fn two_approved_folders_skip_single_folder_work_but_not_other_work() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    let other = f.fixture.dir.path().join("another-checkout");
    std::fs::create_dir(&other).unwrap();
    f.registry(&[(
        PROJECT,
        &[(f.root(), true), (other.to_str().unwrap(), true)],
    )]);
    f.saved_work(db, f.now + 60_000);
    let keeper = "swe:keeper";
    f.slot(
        db,
        &OwnerKey::project(PROJECT),
        keeper,
        default_schedule("keeper"),
        f.now,
    );
    f.round(&module, &engine, f.now).await;
    let (status, error): (String, String) = db.with_connection(|conn| conn.query_row(
        "SELECT last_status, last_error FROM dream_schedules WHERE level = 'project' AND owner_id = ?1 AND task = ?2",
        params![PROJECT, keeper], |row| Ok((row.get(0)?, row.get(1)?)),
    )).unwrap();
    assert_eq!(status, "skipped");
    assert!(error.contains("two folders"), "{error}");
    f.project_runs(PROJECT, &[]);
    f.round(&module, &engine, f.now + 60_000).await;
    f.project_runs(PROJECT, &[f.root()]);
}

#[tokio::test]
async fn an_approved_worktree_does_not_authorize_its_unapproved_main_checkout() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    let repo = Repo::on("main", &[("a.rs", "one\n")]);
    let (_outer, worktree) = repo.worktree("task");
    let worktree = worktree.canonicalize().unwrap();
    let main = repo.path().canonicalize().unwrap();
    let (worktree, main) = (worktree.to_str().unwrap(), main.to_str().unwrap());
    let missing = f.fixture.dir.path().join("missing");
    f.registry(&[(PROJECT, &[(main, false), (missing.to_str().unwrap(), true)])]);
    f.round(&module, &engine, f.now).await;
    f.project_runs(PROJECT, &[]);
    assert!(f.fixture.folder_reads().is_empty());

    f.registry(&[(PROJECT, &[(main, false), (worktree, true)])]);
    f.round(&module, &engine, f.now + 60_000).await;
    f.project_runs(PROJECT, &[worktree]);
    assert_eq!(f.fixture.folder_reads(), [worktree]);

    let restarted = f.fixture.start();
    let new_engine = f.engine();
    f.slot(
        db,
        &OwnerKey::project(PROJECT),
        CLASSIFY_ID,
        default_schedule(CLASSIFY),
        f.now + 120_000,
    );
    f.registry(&[(PROJECT, &[(main, true), (worktree, true)])]);
    f.round(&restarted, &new_engine, f.now + 120_000).await;
    f.project_runs(PROJECT, &[worktree, main]);
    assert_eq!(f.fixture.folder_reads(), [worktree, main]);
}

#[tokio::test]
async fn a_later_chat_moves_tasks_to_its_folder() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.approve();
    f.round(&module, &engine, f.now).await;
    f.project_runs(PROJECT, &[f.root()]);

    let chat = f.fixture.dir.path().join("chat-checkout");
    std::fs::create_dir(&chat).unwrap();
    let chat = chat.to_str().unwrap();
    let mut route = f.fixture.route.clone();
    route.project.as_mut().unwrap().root = chat.into();
    route.workdir = Some(chat.into());
    f.fixture.setup_route(&module, &route).await;
    f.slot(
        db,
        &OwnerKey::project(PROJECT),
        CLASSIFY_ID,
        default_schedule(CLASSIFY),
        f.now + 60_000,
    );
    f.round(&module, &engine, f.now + 60_000).await;
    f.project_runs(PROJECT, &[f.root(), chat]);
}

#[tokio::test]
async fn a_chat_folder_wins_when_the_registry_lists_a_different_folder_in_the_same_round() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now);
    f.approve();

    let chat = f.fixture.dir.path().join("chat-checkout");
    std::fs::create_dir(&chat).unwrap();
    let chat = chat.to_str().unwrap();
    let mut route = f.fixture.route.clone();
    route.project.as_mut().unwrap().root = chat.into();
    route.workdir = Some(chat.into());
    f.fixture.setup_route(&module, &route).await;

    let before_round = f.fixture.folder_reads().len();
    f.round(&module, &engine, f.now).await;
    assert_eq!(&f.fixture.folder_reads()[before_round..], [chat]);
    f.project_runs(PROJECT, &[chat]);
}

#[tokio::test]
async fn a_project_learned_before_its_due_slot_needs_no_pack_reread_until_due() {
    let f = Restart::new();
    let module = f.fixture.start();
    let db = module.context_store().unwrap();
    let engine = f.engine();
    f.saved_work(db, f.now + 120_000);
    f.approve();
    f.round(&module, &engine, f.now).await;
    assert!(engine.run_now_check(db, PROJECT, CLASSIFY, f.now).is_ok());
    assert_eq!(f.fixture.folder_reads(), [f.root()]);
    f.round(&module, &engine, f.now + 60_000).await;
    assert_eq!(f.fixture.folder_reads(), [f.root()]);
    f.project_runs(PROJECT, &[]);
    f.round(&module, &engine, f.now + 120_000).await;
    assert_eq!(f.fixture.folder_reads(), [f.root(); 2]);
    f.project_runs(PROJECT, &[f.root()]);
}

#[tokio::test]
async fn a_discovered_project_carries_the_persons_due_task_after_restart() {
    let f = Restart::new();
    let prior = f.fixture.start();
    let db = prior.context_store().unwrap();
    f.saved_work(db, f.now + DAY);
    f.slot(
        db,
        &OwnerKey::global(),
        REVIEW_ID,
        default_schedule(REVIEW),
        f.now,
    );
    drop(prior);

    f.approve();
    let module = f.fixture.start();
    f.round(&module, &f.engine(), f.now).await;
    assert_eq!(*f.runs.lock().unwrap(), [(REVIEW, Owner::Global)]);
    assert!(module.inner.session_projects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_discovered_project_carries_its_workspaces_due_task_after_restart() {
    const WORKSPACE: &str = "dreamer-restart-workspace";
    let f = Restart::new();
    let prior = f.fixture.start();
    let db = prior.context_store().unwrap();
    f.saved_work(db, f.now + DAY);
    f.slot(
        db,
        &OwnerKey::workspace(WORKSPACE),
        CURATE_WORKSPACE_ID,
        default_schedule(CURATE_WORKSPACE),
        f.now,
    );
    drop(prior);

    let mut pack = Reply::NoPin.project().unwrap();
    pack["result"]["workspace_id"] = json!(WORKSPACE);
    f.fixture.project_reply(pack);
    let projects = [PROJECT, "second-member"].map(|project| {
        json!({
            "projectId": project, "name": project, "roots": [], "implicit": false,
            "refKind": "local", "workspaceId": WORKSPACE,
        })
    });
    f.fixture.workspace(json!({"result": {
        "workspaces": [{"workspaceId": WORKSPACE, "name": "Team", "root": null}],
        "projects": projects, "generation": 1, "incarnation": "dreamer-registry",
    }}));
    f.approve();
    let module = f.fixture.start();
    f.round(&module, &f.engine(), f.now).await;
    assert_eq!(
        *f.runs.lock().unwrap(),
        [(
            CURATE_WORKSPACE,
            Owner::Workspace {
                id: WORKSPACE.into()
            }
        )]
    );
    assert_eq!(f.fixture.registry_reads(), 1);
    assert!(module.inner.session_projects.lock().unwrap().is_empty());
}
