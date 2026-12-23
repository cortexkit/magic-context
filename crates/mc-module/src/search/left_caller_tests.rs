//! Whoever asked for a hint leaves before the answer: the hook's caller ran
//! out of its own time, or its connection dropped. The search stops, and
//! the session goes on exactly as after a hint that found nothing.

use super::*;
use crate::search::held_rows::HeldRows;

const ROWS: u64 = 5_000;
/// SQLite asks whether to stop after every 1,000 steps of its virtual
/// machine, and reading one row takes several.
const ROWS_AFTER_STOP: u64 = 1_000;
/// The hint's search lists the project's memories twice.
const WHOLE_SEARCH: u64 = 2 * ROWS;
const PROMPT: &str = "Carry on with the parser fix";
const NOW: u64 = 30 * 60_000;

/// A session in a project whose memories say nothing about [`PROMPT`], and
/// the count of the memories its searches read.
async fn fixture(hold: bool) -> (Fixture, Arc<HeldRows>) {
    let mut f = Fixture::new("head", hold).await;
    f.route.project = Some(crate::route::Project {
        id: "project".into(),
        // The saved state names the folder, so both sessions of a
        // comparison need the same one. Nothing reads it.
        root: "/no-such-folder/parser".into(),
    });
    f.module.setup(f.route.clone(), f.setup.clone()).unwrap();
    f.module.idle_foreground(f.key()).await.unwrap();
    f.drain_quiet_work().await;
    let db = f.module.inner.db.as_ref().unwrap();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for id in 1..=ROWS as i64 {
            tx.prepare_cached(
                "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                    normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, 'project', 'project', 'swe:project-rules', 'WORKFLOW_RULES',
                    'Water zebra plants daily.', ?1, 0, 0, 0, 0)",
            )
            .unwrap()
            .execute([id])
            .unwrap();
        }
        tx.commit().unwrap();
    });
    let rows = Arc::new(HeldRows::default());
    db.with_search_reader(|conn, _| rows.count_memories(conn));
    (f, rows)
}

/// Wait until every blocking search let go of the store.
fn readers_are_back(f: &Fixture, holders: usize) {
    let started = std::time::Instant::now();
    while Arc::strong_count(f.module.inner.db.as_ref().unwrap()) > holders {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "the reader did not end"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Ask for a hint and leave while its reader is held. The worker finishes
/// the job without waiting for the reader; then the reader goes on.
async fn leave_while_searching(f: &Fixture, rows: &HeldRows) {
    let holders = Arc::strong_count(f.module.inner.db.as_ref().unwrap());
    let (reached, release) = rows.hold_at(10);
    {
        let ask = f.module.pre_user(f.key(), PROMPT, NOW);
        tokio::pin!(ask);
        tokio::select! {
            biased;
            _ = &mut ask => panic!("the hint answered before its reader was held"),
            held = reached => held.unwrap(),
        }
    }
    f.module.idle_foreground(f.key()).await.unwrap();
    assert_eq!(rows.read(), 10, "the job waited for its reader");
    release.send(()).unwrap();
    readers_are_back(f, holders);
    let read = rows.read();
    assert!(
        read < 10 + ROWS_AFTER_STOP,
        "read {read} of {WHOLE_SEARCH} rows"
    );
}

async fn find_nothing(f: &Fixture, rows: &HeldRows) {
    rows.reset();
    let answer = f.module.pre_user(f.key(), PROMPT, NOW).await;
    assert_eq!(answer.append, None);
    assert_eq!(rows.read(), WHOLE_SEARCH, "the search must have run whole");
    f.module.idle_foreground(f.key()).await.unwrap();
}

/// Everything a later job or an app can see of the session.
async fn state(f: &Fixture) -> (Vec<View>, Value, Vec<Value>, Value) {
    let views = f.client().offered.lock().unwrap().clone();
    let summarizer = f
        .module
        .inner
        .app_read
        .summarizer_read_at(f.key(), NOW as i64 + 1)
        .await;
    (views, f.saved(), f.app_reads().await, summarizer)
}

/// The state right after the hook, and after the session's next work.
async fn states(f: &Fixture) -> Vec<(Vec<View>, Value, Vec<Value>, Value)> {
    let after_hook = state(f).await;
    f.notice(3, Some(text(5, "e")), Some(10_000)).await;
    f.drop_tag(3, 4, 72_000).await;
    vec![after_hook, state(f).await]
}

#[tokio::test(start_paused = true)]
async fn caller_that_leaves_during_the_search_changes_nothing_else() {
    let (left, left_rows) = fixture(true).await;
    let (stayed, stayed_rows) = fixture(true).await;
    leave_while_searching(&left, &left_rows).await;
    find_nothing(&stayed, &stayed_rows).await;
    assert_eq!(states(&left).await, states(&stayed).await);
}

/// The freed session's carry answers the hook, and is resumed after it.
#[tokio::test(start_paused = true)]
async fn caller_that_leaves_a_freed_session_changes_nothing_it_carries() {
    let (left, left_rows) = fixture(false).await;
    let (stayed, stayed_rows) = fixture(false).await;
    for f in [&left, &stayed] {
        f.wait_for_quiet().await;
        assert!(f.quiet(), "the session was not freed");
    }
    leave_while_searching(&left, &left_rows).await;
    find_nothing(&stayed, &stayed_rows).await;
    assert_eq!(states(&left).await, states(&stayed).await);
}

/// A job can still be queued when its caller leaves. Its search then does
/// not start.
#[tokio::test(start_paused = true)]
async fn caller_that_leaves_before_its_job_starts_costs_no_search() {
    let (f, rows) = fixture(true).await;
    let (reached, release) = rows.hold_at(10);
    let first = f.module.pre_user(f.key(), PROMPT, NOW);
    tokio::pin!(first);
    tokio::select! {
        biased;
        _ = &mut first => panic!("the hint answered before its reader was held"),
        held = reached => held.unwrap(),
    }
    {
        let queued = f.module.pre_user(f.key(), PROMPT, NOW);
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => panic!("the queued job overtook the held one"),
            () = std::future::ready(()) => {}
        }
    }
    release.send(()).unwrap();
    first.await;
    f.module.idle_foreground(f.key()).await.unwrap();
    assert_eq!(rows.read(), WHOLE_SEARCH, "only the first search may read");
}
