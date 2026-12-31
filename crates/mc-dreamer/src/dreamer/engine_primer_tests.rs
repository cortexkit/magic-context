//! `refresh-primers` through the engine when a primer's child fails or saves
//! nothing: the run goes on with the other primers, stops when the provider
//! is what fails, and puts the primers it could not answer behind the others
//! on later nights.

use std::sync::Arc;

use cortexkit_role_llm_runner::run::{RunError, RunResult};
use cortexkit_role_llm_runner::tool_calls::{outcomes, RunToolCall, ToolCallsPage};

use super::*;
use crate::dreamer::run::tests::{dispatch_fence::DispatchFence, reading_client, Client, Ends};
use crate::dreamer::tasks::refresh_primers::promote::{tests::insert_primer, Primer};
use crate::dreamer::tasks::refresh_primers::RefreshPrimers;

const PROJECT: &str = "pj-primer-runs";
#[cfg(feature = "memory-replica")]
const ROLE: &str = "dreamer.pj-primer-runs";
const ANSWER: &str = r#"{"answer":"Read from the code."}"#;
/// How many primers the tests' projects have at most.
const MOST: i64 = 6;

/// How the children of one primer end.
#[derive(Clone, Copy, Debug)]
enum Child {
    Answers,
    /// It answers that it found nothing.
    Empty,
    /// The provider refuses this one request.
    Refused,
    /// It replies in prose, also when asked for the answer alone.
    Prose,
    /// It is still reading when its steps run out.
    StepLimit,
    /// The provider fails without saying the request is at fault.
    Outage,
}

impl Child {
    fn ends(self) -> Vec<Ends> {
        match self {
            Self::Answers => vec![Ends::Reply(ANSWER)],
            Self::Empty => vec![Ends::Reply(r#"{"answer":""}"#)],
            Self::Refused => vec![Ends::Result(Box::new(
                RunResult::new("run", "error").with_error(RunError::new(
                    "permanent",
                    "the prompt is refused",
                    "request_invalid",
                )),
            ))],
            Self::Prose => vec![Ends::Reply("I read it."), Ends::Reply("I did read it.")],
            Self::StepLimit => vec![Ends::StepCapped(40)],
            Self::Outage => vec![Ends::Error("the provider is down")],
        }
    }
}

struct Run {
    outcome: String,
    error: Option<String>,
    applied: i64,
    dropped: Vec<Value>,
    batches: Vec<Value>,
}

impl Run {
    /// The primers the run recorded as tried without a saved answer.
    fn unsaved(&self) -> Vec<i64> {
        self.batches
            .iter()
            .filter_map(|batch| batch["unsaved_primer_id"].as_i64())
            .collect()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: Arc<ContextDb>,
    engine: Arc<Engine>,
}

impl Fixture {
    /// A project with primers 1 to `primers`, all stale, primer 1 the least
    /// recently refreshed.
    fn new(primers: i64) -> Self {
        Self::with_engine(primers, |engine| {
            engine.with_leases(crate::dreamer::lease_double::SampleLeases::granting())
        })
    }

    fn with_engine(primers: i64, set_up: impl FnOnce(Engine) -> Engine) -> Self {
        assert!(primers <= MOST);
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        db.with_connection(|conn| {
            for id in 1..=primers {
                insert_primer(
                    conn,
                    &Primer {
                        id,
                        project: PROJECT.into(),
                        question: question(id),
                        embedding: None,
                        model: None,
                        answer: "It works.".into(),
                        support: 2,
                        last_observed_at: Some(1_000),
                        answer_refreshed_at: Some(id),
                        sources: Vec::new(),
                        created_at: 1,
                        updated_at: 1,
                        revision: 1,
                    },
                    "active",
                );
            }
        });
        let engine = Arc::new(set_up(Engine::new("this", vec![Box::new(RefreshPrimers)])));
        engine.see_project(
            &db,
            PROJECT,
            dir.path().to_str().unwrap(),
            Arc::new(crate::memory_profile::prompt_profile(None).unwrap()),
            &Settings::default(),
            1,
        );
        Self {
            _dir: dir,
            db,
            engine,
        }
    }

    /// Run the task once, now due, and return the primers it asked about, in
    /// order, with the run's record. Each entry of `children` says how the
    /// child of the next primer ends.
    async fn night(&self, children: &[Child]) -> (Vec<i64>, Run) {
        self.night_with(client(children)).await
    }

    async fn night_with(&self, client: Client) -> (Vec<i64>, Run) {
        self.db
            .with_connection(|conn| conn.execute("UPDATE dream_schedules SET next_due_at = 1", []))
            .unwrap();
        let client = Arc::new(client);
        DispatchFence::tick(
            &self.engine,
            &self.db,
            &client,
            &Settings::default(),
            now_ms(),
        )
        .settled(&self.engine)
        .await;
        let asked = client
            .sends
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, request)| {
                let prompt = request.prompt.as_deref()?;
                (1..=MOST).find(|id| prompt.contains(&question(*id)))
            })
            .collect();
        (asked, self.last_run())
    }

    fn last_run(&self) -> Run {
        let list = |json: Option<String>| -> Vec<Value> {
            json.map_or_else(Vec::new, |json| serde_json::from_str(&json).unwrap())
        };
        self.db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT outcome, error, applied, dropped_json, batches_json
                       FROM dream_task_runs ORDER BY id DESC LIMIT 1",
                    [],
                    |row| {
                        Ok(Run {
                            outcome: row.get(0)?,
                            error: row.get(1)?,
                            applied: row.get(2)?,
                            dropped: list(row.get(3)?),
                            batches: list(row.get(4)?),
                        })
                    },
                )
            })
            .unwrap()
    }

    /// The schedule's last status and its failures in a row, as the
    /// project's dreamer page shows them.
    fn schedule(&self) -> (String, i64) {
        self.db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT last_status, failures FROM dream_schedules",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .unwrap()
    }

    /// Every primer was asked about again after its last refresh.
    fn all_stale_again(&self) {
        self.db
            .with_connection(|conn| {
                conn.execute(
                    "UPDATE primers SET last_observed_at = ?1",
                    [now_ms() + 24 * 60 * 60 * 1000],
                )
            })
            .unwrap();
    }

    /// The primers whose stored answer is a refreshed one.
    fn answered(&self) -> Vec<i64> {
        self.db
            .with_connection(|conn| {
                conn.prepare(
                    "SELECT id FROM primers WHERE answer = 'Read from the code.' ORDER BY id",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
            })
            .unwrap()
    }
}

fn question(id: i64) -> String {
    format!("How does part {id} work?")
}

/// A runner with one model, whose children end as `children` say, each after
/// a successful read.
fn client(children: &[Child]) -> Client {
    let ends: Vec<Ends> = children.iter().flat_map(|child| child.ends()).collect();
    let mut client = reading_client(&["p/a"], &ends);
    client.tool_calls_available = true;
    client
        .tool_calls_pages
        .lock()
        .unwrap()
        .extend(children.iter().map(|_| {
            let call = RunToolCall::new("call", "read", json!({}), outcomes::SUCCEEDED, 1);
            Ok(ToolCallsPage::new("run", vec![call]))
        }));
    client
}

#[tokio::test(start_paused = true)]
async fn a_nightly_primer_cannot_copy_a_memory_deleted_while_its_child_was_running() {
    use mc_db::side_chats::{self, Scope};
    const DELETED: &str = "The Zephyr pilot account is tied to the mint environment.";
    const ANSWER: &str =
        r#"{"answer":"The Zephyr pilot account is tied to the mint environment."}"#;
    let fixture = Fixture::new(1);
    fixture.db.with_connection(|conn| conn.execute("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at)
              VALUES(1,'project',?1,'swe:naming','NAMING',?2,'hash',1,1,1,1)", rusqlite::params![PROJECT,DELETED])).unwrap();
    let mut client = client(&[Child::Answers]);
    client.ends.lock().unwrap()[0] = Ends::Reply(ANSWER);
    let db = Arc::clone(&fixture.db);
    client.before_child_result = Some(Box::new(move |_| {
        db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            assert_eq!(
                tx.execute("DELETE FROM memories WHERE content=?1", [DELETED])
                    .unwrap(),
                1
            );
            side_chats::deleted(
                &tx,
                &[Scope::MemoryOwner {
                    level: "project",
                    id: PROJECT,
                }],
                now_ms(),
            )
            .unwrap();
            tx.commit().unwrap();
        })
    }));
    let (asked, run) = fixture.night_with(client).await;
    assert_eq!(asked, [1]);
    let answer: String = fixture
        .db
        .with_connection(|conn| {
            conn.query_row("SELECT answer FROM primers WHERE id=1", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert_eq!(answer, "It works.", "the new answer quotes deleted text");
    assert_eq!(run.applied, 0);
    assert_eq!(fixture.schedule().1, 0, "deletion is not a failed attempt");
}

#[test]
fn only_mapping_and_classifying_have_independent_memory_writes() {
    let mut independent: Vec<_> = crate::dreamer::tasks()
        .iter()
        .map(|task| task.kind())
        .filter(|kind| independent_memory_writes(kind))
        .collect();
    independent.sort_unstable();
    assert_eq!(independent, ["classify-memories", "map-memories"]);
}

#[tokio::test(start_paused = true)]
async fn one_failing_primer_leaves_the_other_four_answered() {
    for (failing, kind, reason) in [
        (Child::Refused, "deferred", "the prompt is refused"),
        (Child::Prose, "unreadable", "the reply can't be used"),
        (Child::StepLimit, "deferred", "the run ended max_steps"),
        (Child::Outage, "deferred", "the provider is down"),
    ] {
        let fixture = Fixture::new(5);
        let answers = Child::Answers;
        let (asked, run) = fixture
            .night(&[answers, failing, answers, answers, answers])
            .await;
        assert_eq!(asked, [1, 2, 3, 4, 5], "{failing:?}");
        assert_eq!(fixture.answered(), [1, 3, 4, 5], "{failing:?}");
        assert_eq!(
            (run.outcome.as_str(), run.error.as_deref()),
            ("applied", None)
        );
        assert_eq!(run.applied, 4);
        assert_eq!(fixture.schedule(), ("applied".into(), 0));
        // The run's record names the primer and why it has no new answer.
        assert_eq!(run.unsaved(), [2]);
        assert!(run.batches[1]["error"].as_str().unwrap().contains(reason));
        assert_eq!(run.dropped.len(), 1);
        assert_eq!(run.dropped[0]["kind"], kind);
        let text = run.dropped[0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("primer 2: ") && text.contains(reason),
            "{text}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn two_provider_failures_in_a_row_end_the_run() {
    let fixture = Fixture::new(5);
    let (asked, run) = fixture
        .night(&[Child::Answers, Child::Outage, Child::Outage])
        .await;
    assert_eq!(asked, [1, 2, 3]);
    assert_eq!(run.outcome, "failed");
    assert!(run.error.unwrap().contains("the provider is down"));
    assert_eq!(fixture.schedule(), ("failed".into(), 1));
    // The answer saved before stays, and the next run starts with the
    // primers this one never reached.
    assert_eq!(fixture.answered(), [1]);
    let answers = [Child::Answers; 4];
    assert_eq!(fixture.night(&answers).await.0, [4, 5, 2, 3]);
}

#[tokio::test(start_paused = true)]
async fn a_primers_own_failure_or_an_answer_between_two_provider_failures_keeps_the_run_going() {
    for between in [Child::Refused, Child::Prose, Child::StepLimit, Child::Empty] {
        let fixture = Fixture::new(5);
        let (asked, run) = fixture
            .night(&[
                Child::Outage,
                between,
                Child::Outage,
                Child::Answers,
                Child::Outage,
            ])
            .await;
        assert_eq!(asked, [1, 2, 3, 4, 5], "{between:?}");
        assert_eq!(run.outcome, "applied");
        assert_eq!(run.unsaved(), [1, 2, 3, 5]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_primer_that_saved_nothing_goes_last_the_next_night() {
    for unsaved in [Child::Refused, Child::Outage, Child::Empty] {
        let fixture = Fixture::new(5);
        let answers = Child::Answers;
        fixture
            .night(&[unsaved, answers, answers, answers, answers])
            .await;
        fixture.all_stale_again();
        let (asked, _) = fixture.night(&[answers; 5]).await;
        assert_eq!(asked.last(), Some(&1), "{unsaved:?}: {asked:?}");
        assert_eq!(asked.len(), 5);
    }
}

#[tokio::test(start_paused = true)]
async fn five_primers_that_always_fail_do_not_keep_a_sixth_from_its_answer() {
    let fixture = Fixture::new(6);
    let fails = Child::Refused;
    assert_eq!(fixture.night(&[fails; 5]).await.0, [1, 2, 3, 4, 5]);
    let (asked, run) = fixture
        .night(&[Child::Answers, fails, fails, fails, fails])
        .await;
    assert_eq!(asked, [6, 1, 2, 3, 4]);
    assert_eq!(fixture.answered(), [6]);
    assert_eq!(run.outcome, "applied");
    // The failing ones take turns: the one left out last night comes first.
    assert_eq!(fixture.night(&[fails; 5]).await.0, [5, 1, 2, 3, 4]);
}

#[tokio::test(start_paused = true)]
async fn a_primer_that_failed_long_ago_is_tried_again() {
    let fixture = Fixture::new(1);
    fixture.night(&[Child::Prose]).await;
    fixture
        .db
        .with_connection(|conn| {
            conn.execute(
                "UPDATE dream_task_runs SET started_at = 10, ended_at = 20",
                [],
            )
        })
        .unwrap();
    let (asked, run) = fixture.night(&[Child::Answers]).await;
    assert_eq!(asked, [1]);
    assert_eq!(run.outcome, "applied");
    assert_eq!(fixture.answered(), [1]);
}

#[tokio::test(start_paused = true)]
async fn a_night_on_which_every_primer_failed_counts_as_failed() {
    let fixture = Fixture::new(3);
    let (asked, run) = fixture
        .night(&[Child::Refused, Child::Prose, Child::StepLimit])
        .await;
    assert_eq!(asked, [1, 2, 3]);
    assert_eq!(run.outcome, "failed");
    assert!(run.error.unwrap().contains("the prompt is refused"));
    assert_eq!(fixture.schedule(), ("failed".into(), 1));

    // A single provider failure is no different when no other primer is left.
    let fixture = Fixture::new(1);
    let (_, run) = fixture.night(&[Child::Outage]).await;
    assert_eq!(run.outcome, "failed");

    // A child that looked and found nothing did its work.
    let fixture = Fixture::new(2);
    let log = crate::test_log::capture();
    let (_, run) = fixture.night(&[Child::Refused, Child::Empty]).await;
    let log = log.text();
    let ended = log
        .lines()
        .find(|line| line.contains("a task run ended"))
        .unwrap();
    assert!(
        ended.contains("the answers held nothing to save"),
        "{ended}"
    );
    assert_eq!(
        (run.outcome.as_str(), run.error.as_deref()),
        ("nothing_to_do", None)
    );
    assert_eq!(fixture.schedule(), ("nothing_to_do".into(), 0));
}

/// Another writer takes the project's lock while the first child works: the
/// run stops there, and the primer whose answer it discarded is not recorded
/// as one that could not be answered.
#[tokio::test(start_paused = true)]
async fn a_lost_lock_ends_the_run_at_once() {
    for child in [Child::Answers, Child::Refused] {
        let fixture = Fixture::new(5);
        let mut client = client(&[child; 5]);
        let db = Arc::clone(&fixture.db);
        client.before_child_result = Some(Box::new(move |_| {
            db.with_connection(|conn| conn.execute("UPDATE dream_locks SET holder = 'other'", []))
                .unwrap();
        }));
        let (asked, run) = fixture.night_with(client).await;
        assert_eq!(asked, [1], "{child:?}");
        assert_eq!(run.outcome, "lock_lost", "{child:?}");
        assert!(fixture.answered().is_empty());
        if matches!(child, Child::Answers) {
            assert_eq!(run.unsaved(), [0_i64; 0]);
        }
    }
}

/// The same for the role lease that lets this computer run the project's
/// nightly tasks: it lapses while the first child works.
#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn a_lapsed_role_lease_ends_the_run_at_once() {
    use crate::dreamer::lease_double::{notices, SampleLeases, Step};
    use std::sync::atomic::{AtomicU64, Ordering};

    for child in [Child::Answers, Child::Refused] {
        let leases = SampleLeases::new();
        let held = notices("lapsed.json", "dreamer.workspace_02").remove(0);
        let now = Arc::new(AtomicU64::new(held.issued_at_ms));
        leases.script(ROLE, vec![Step::Notice(held)]);
        let clock = Arc::clone(&now);
        let fixture = Fixture::with_engine(5, |engine| {
            engine
                .with_leases(leases)
                .with_clock(Arc::new(move || clock.load(Ordering::SeqCst)))
        });
        let mut client = client(&[child; 5]);
        client.before_child_result = Some(Box::new(move |_| {
            now.fetch_add(45_000, Ordering::SeqCst);
        }));
        let (asked, run) = fixture.night_with(client).await;
        assert_eq!(asked, [1], "{child:?}");
        assert_eq!(run.outcome, "lease_lost", "{child:?}");
        assert!(fixture.answered().is_empty());
        if matches!(child, Child::Answers) {
            assert_eq!(run.unsaved(), [0_i64; 0]);
        }
    }
}
