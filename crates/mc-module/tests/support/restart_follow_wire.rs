//! A summary run that a restart of ck-mc cuts is followed, not sent again.
//!
//! The runner holds the first summarizer run `active`. Once ck-mc has kept
//! the run's id in its send record, the test stops the ck-mc process; the
//! daemon starts it again, the runner sets the session up in the new
//! process, and the run is let finish. The new process must publish the
//! summary from that first run, and the runner must see no second run for
//! the same messages.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mc_mock_runner::script::Step;
use mc_mock_runner::subc::{SignalRequest, MOCK_SIGNAL};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::*;

/// A first-turn send record as the test reads it from ck-mc's store.
#[derive(Debug, PartialEq, Eq)]
struct Record {
    stage_key: String,
    state: String,
    run_id: Option<String>,
    chunk_start: i64,
}

/// The session's newest first-turn record, if there is one yet.
fn first_turn(context_db: &Path, session: &str) -> Option<Record> {
    let conn = Connection::open_with_flags(context_db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.busy_timeout(Duration::from_secs(5)).ok()?;
    conn.query_row(
        "SELECT stage_key, state, json_extract(request_json, '$.runId'),
                json_extract(request_json, '$.chunkStart')
         FROM memory_stage_attempts WHERE stage = 'turn_one' AND session_id = ?1
         ORDER BY rowid DESC LIMIT 1",
        [session],
        |row| {
            Ok(Record {
                stage_key: row.get(0)?,
                state: row.get(1)?,
                run_id: row.get(2)?,
                chunk_start: row.get(3)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

/// Wait, up to the start timeout, for `found` to give an answer.
async fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The file name of the program process `pid` runs, read from `/proc`.
fn program_of(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_owned)
}

/// The parent of process `pid`, read from `/proc`.
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name in parentheses may hold spaces; the fields after it
    // are the state and then the parent's id.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// This stack's ck-mc process: the `ckdev-mc` program the daemon this
/// stack started runs. The launched copies of the programs are shared by
/// every stack a test run starts at once, so the program alone does not
/// tell which stack a process belongs to.
fn module_process(stack: &Stack) -> Option<u32> {
    let started: Vec<u32> = stack
        ._processes
        .iter()
        .map(|process| process.0.id())
        .collect();
    std::fs::read_dir("/proc")
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find(|&pid| {
            parent_of(pid).is_some_and(|parent| started.contains(&parent))
                && program_of(pid).as_deref() == Some("ckdev-mc")
        })
}

async fn signal(stack: &Stack, name: &str) {
    let consumer = SubcConsumer::connect(&stack.connection_file, ConsumerOptions::default())
        .await
        .unwrap();
    consumer
        .call(
            RouteTarget::ManagementSurface {
                module_id: RUNNER.into(),
            },
            BindIdentity::new("mock", "wire-test"),
            wire::encode(
                MOCK_SIGNAL,
                &SignalRequest {
                    name: name.to_owned(),
                },
            ),
            CallOptions::default(),
        )
        .await
        .unwrap();
}

/// Play the steps as written, without the wait for ck-mc's notices that
/// [`play`] puts after each one: while ck-mc is stopped, nothing may ask it
/// anything.
async fn play_as_written(stack: &Stack, request: &PlayRequest) -> Report {
    let consumer = SubcConsumer::connect(&stack.connection_file, ConsumerOptions::default())
        .await
        .unwrap();
    let options = CallOptions {
        timeout: Duration::from_secs(300),
        ..CallOptions::default()
    };
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: RUNNER.into(),
                },
                BindIdentity::new("mock", "wire-test"),
                wire::encode(MOCK_PLAY, request),
                options.clone(),
            )
            .await;
        match reply {
            Ok(bytes) => return serde_json::from_slice(&bytes).unwrap(),
            // Either module may still be registering.
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => panic!("mock.play failed: {error:?}"),
        }
    }
}

/// What the test does outside the runner while the scenario plays: stop
/// ck-mc once its send record names the run, let the scenario go on, and
/// wait for the summary to be published. Returns the record as it was when
/// ck-mc stopped and as it was published.
async fn restart_ck_mc(stack: &Stack, context_db: PathBuf, session: &str) -> (Record, Record) {
    let dispatched = until("a first turn whose run was named", || {
        first_turn(&context_db, session).filter(|record| record.state == "dispatched")
    })
    .await;
    let pid = module_process(stack).expect("ck-mc runs");
    assert!(Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap()
        .success());
    until("the old ck-mc process to end", || {
        (!Path::new(&format!("/proc/{pid}")).exists()).then_some(())
    })
    .await;
    signal(stack, "ck-mc-stopped").await;
    let published = until("a published first turn", || {
        first_turn(&context_db, session).filter(|record| record.state == "published")
    })
    .await;
    signal(stack, "published").await;
    (dispatched, published)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the daemon and mock runner binaries; run through scripts/wire-gate.sh"]
async fn a_summary_run_cut_by_a_ck_mc_restart_is_followed_and_published_once() {
    let stack = start_stack();
    let mut config = config("head");
    config.context_window = 100_000;
    config.project = Some(mc_mock_runner::runner::Project {
        id: "pj-wire".into(),
        root: stack.project_root.to_string_lossy().into_owned(),
    });
    let session = config.session.session.clone();
    let read = || {
        Step::Model(Turn {
            reasoning_tokens: Some(50),
            text: Some("Reading the next file.".into()),
            tools: vec![ToolCall::ok(
                "read",
                json!({"path": "a.rs"}),
                "x".repeat(48_000),
            )],
            output_tokens: 20,
            ..Turn::default()
        })
    };
    let timeout_ms = START_TIMEOUT.as_millis() as u64;
    let mut steps = vec![Step::HoldChildRuns];
    for prompt in ["Look at a.rs.", "Now b.rs.", "And c.rs."] {
        steps.extend([
            Step::User {
                text: prompt.into(),
            },
            read(),
            read(),
            answer(),
        ]);
    }
    steps.extend([
        Step::Await {
            condition: AwaitCondition::NoticesProcessed,
            timeout_ms,
        },
        Step::Await {
            condition: AwaitCondition::ChildRuns { count: 1 },
            timeout_ms,
        },
        // From here on nothing asks ck-mc anything until it was started
        // again and the session set up in it.
        Step::AwaitSignal {
            name: "ck-mc-stopped".into(),
            timeout_ms,
        },
        Step::ReleaseChildRuns,
        Step::SetupAgain { timeout_ms },
        // A turn after the restart, so a pass that would send the chunk
        // again has its notice.
        Step::User {
            text: "Carry on.".into(),
        },
        answer(),
        Step::AwaitSignal {
            name: "published".into(),
            timeout_ms,
        },
    ]);
    let context_db = stack.root().join("data/cortexkit/magic-context/context.db");
    let request = PlayRequest { config, steps };
    let (report, (dispatched, published)) = tokio::join!(
        play_as_written(&stack, &request),
        restart_ck_mc(&stack, context_db, &session),
    );
    assert!(report.model_errors.is_empty(), "{:?}", report.model_errors);
    assert!(report.call_errors.is_empty(), "{:?}", report.call_errors);
    let chunk = format!("{session}:mc-summary:{}-", dispatched.chunk_start);
    let runs: std::collections::BTreeSet<_> = report
        .child_runs
        .iter()
        .filter(|child| child.starts_with(&chunk))
        .collect();
    assert_eq!(
        runs.len(),
        1,
        "one summarizer run for the chunk: {:?}",
        report.child_runs
    );
    assert_eq!(
        (published.stage_key.as_str(), published.run_id.as_deref()),
        (dispatched.stage_key.as_str(), dispatched.run_id.as_deref()),
        "the summary is published from the first run"
    );
}
