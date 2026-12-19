//! Docs upkeep through the engine when the model's last message after its
//! reads holds no answer: the child is asked once for the answer alone, and
//! that answer is applied, or the run fails quoting both replies.

use std::sync::Arc;

use super::*;
use crate::dreamer::checkout::tests::Repo;
use crate::dreamer::run::tests::{
    completed, dispatch_fence::DispatchFence, reading_client, Client, Ends,
};
use crate::dreamer::tasks::maintain_docs::tests::{replacement, ARCHITECTURE, STRUCTURE};
use crate::dreamer::tasks::maintain_docs::MaintainDocs;

const PROJECT: &str = "pj-docs-reformat";
/// The model's last message after a long run of reads, with no answer in it.
const PROSE: &str = "I read the parser and both documents. They still describe the code.";

/// A project whose docs-upkeep task has recorded its first commit, then a
/// commit that changes a file the documents name, so the next run asks a
/// model.
struct Fixture {
    _dir: tempfile::TempDir,
    repo: Repo,
    db: Arc<ContextDb>,
    engine: Arc<Engine>,
}

impl Fixture {
    async fn new() -> Self {
        let repo = Repo::new(&[
            ("ARCHITECTURE.md", ARCHITECTURE),
            ("STRUCTURE.md", STRUCTURE),
            ("src/parser.rs", "fn parse() {}\n"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let engine = Arc::new(
            Engine::new("this", vec![Box::new(MaintainDocs::default())])
                .with_leases(crate::dreamer::lease_double::SampleLeases::granting()),
        );
        let mut profile = crate::memory_profile::prompt_profile(None).unwrap();
        for declaration in profile.body["tasks"].as_array_mut().unwrap() {
            if declaration["kind"] == "maintain-docs" {
                declaration["enabled"] = json!(true);
            }
        }
        engine.see_project(
            &db,
            PROJECT,
            repo.path().to_str().unwrap(),
            Arc::new(profile),
            &Settings::default(),
            now_ms(),
        );
        let fixture = Self {
            _dir: dir,
            repo,
            db,
            engine,
        };
        // The first run only records the current commit.
        let first = fixture.run(&[]).await;
        assert!(first.sends.lock().unwrap().is_empty());
        fixture
            .repo
            .write(&[("src/parser.rs", "fn parse() { todo!() }\n")]);
        fixture.repo.commit("parser");
        fixture
    }

    /// Run the task once, now due, on one model whose runs end with `ends`.
    async fn run(&self, ends: &[Ends]) -> Arc<Client> {
        self.db
            .with_connection(|conn| conn.execute("UPDATE dream_schedules SET next_due_at = 1", []))
            .unwrap();
        let client = Arc::new(reading_client(&["p/a"], ends));
        DispatchFence::tick(
            &self.engine,
            &self.db,
            &client,
            &Settings::default(),
            now_ms(),
        )
        .settled(&self.engine)
        .await;
        client
    }

    /// The last run's outcome, error and batches.
    fn last_run(&self) -> (String, Option<String>, Vec<Value>) {
        let (outcome, error, batches): (String, Option<String>, String) = self
            .db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT outcome, error, batches_json FROM dream_task_runs ORDER BY id DESC LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            })
            .unwrap();
        (outcome, error, serde_json::from_str(&batches).unwrap())
    }

    fn pending(&self) -> Option<crate::docs_proposals::Proposal> {
        self.db
            .with_connection(|conn| crate::docs_proposals::pending_of(conn, PROJECT))
            .unwrap()
    }
}

/// The prompts of every send after the first, in order.
fn follow_ups(client: &Client) -> Vec<String> {
    client.sends.lock().unwrap()[1..]
        .iter()
        .map(|(_, request)| request.prompt.clone().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn prose_then_an_empty_array_ends_with_nothing_to_do() {
    let fixture = Fixture::new().await;
    let client = fixture.run(&[Ends::Reply(PROSE), Ends::Reply("[]")]).await;
    let (outcome, error, _) = fixture.last_run();
    assert_eq!(outcome, "nothing_to_do", "{error:?}");
    assert_eq!(
        follow_ups(&client),
        [crate::dreamer::run::reformat_message(
            "the reply holds no JSON array of section changes",
            crate::dreamer::tasks::maintain_docs::REFORMAT,
        )]
    );
    assert!(fixture.pending().is_none());
}

#[tokio::test]
async fn prose_then_a_change_set_applies_the_changes() {
    let fixture = Fixture::new().await;
    let answer = replacement().to_string();
    fixture
        .run(&[
            Ends::Reply(PROSE),
            Ends::Result(Box::new(completed(&answer, None))),
        ])
        .await;
    let (outcome, error, _) = fixture.last_run();
    assert_ne!(outcome, "failed", "{error:?}");
    let pending = fixture.pending().expect("the change is proposed");
    assert_eq!(pending.changes.len(), 1);
    assert_eq!(pending.changes[0].heading, "## Core");
}

#[tokio::test]
async fn two_unusable_replies_fail_the_run_quoting_both() {
    let fixture = Fixture::new().await;
    let client = fixture
        .run(&[
            Ends::Spent(PROSE, 200_000),
            Ends::Spent("Still no changes needed.", 1_000),
        ])
        .await;
    let (outcome, error, batches) = fixture.last_run();
    assert_eq!(outcome, "failed");
    assert_eq!(follow_ups(&client).len(), 1, "one format request, no more");
    let recorded = batches[0]["error"].as_str().unwrap();
    assert_eq!(error.as_deref(), Some(recorded));
    assert!(
        recorded.contains(&format!("the first reply began {PROSE:?}"))
            && recorded.contains("the second began \"Still no changes needed.\""),
        "{recorded}"
    );
    assert!(fixture.pending().is_none());
}
