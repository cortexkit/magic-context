//! A retire cut off at any commit of `context.db`, or between the two
//! stores, ends after a restart in the same store an uninterrupted retire
//! leaves. From the second independent review's probes.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::Connection;

use super::fixture_tests::{dump, seed_session, GONE, HARNESS, OTHER};
use super::support_tests::{keep_state, TestHost};
use crate::retire::rows::{self, Role, Row};
use crate::retire::Retire;

/// The retired agent: the one the fixture's observations name.
const OLD: &str = super::fixture_tests::AGENT;

fn state(conn: &Connection) -> Option<String> {
    rows::decided(conn, GONE).unwrap().map(|(state, _)| state)
}

fn fixture(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    let conn = super::fixture_tests::store(dir);
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    assert!(seed_session(&conn, OTHER, HARNESS, 2).is_empty());
    let key = SessionRef::new("runner", HARNESS, GONE);
    rows::insert(
        &conn,
        &Row {
            session: key,
            agent_id: OLD.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
}

fn host_seeding(dir: &std::path::Path, seed: bool) -> Arc<TestHost> {
    let conn = Connection::open(dir.join("context.db")).unwrap();
    let host = Arc::new(TestHost::new(conn, dir));
    if seed {
        keep_state(&host.store, &SessionRef::new("runner", HARNESS, GONE));
        keep_state(&host.store, &SessionRef::new("runner", HARNESS, OTHER));
    }
    host
}

fn open_host(dir: &std::path::Path) -> Arc<TestHost> {
    host_seeding(dir, false)
}

fn copy_fixture(base: &std::path::Path, dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::copy(base.join("context.db"), dir.join("context.db")).unwrap();
    std::fs::copy(base.join("sessions.db"), dir.join("sessions.db")).unwrap();
}

fn normalize(map: &mut BTreeMap<String, Vec<String>>) {
    // The retire's own records carry times; their state is asserted apart.
    for table in crate::context_migrations::retire_114::TABLES {
        map.remove(*table);
    }
    for table in ["replica_outbox", "replica_ids"] {
        if let Some(rows) = map.get_mut(table) {
            *rows = rows
                .iter()
                .map(|row| row.split(',').take(3).collect::<Vec<_>>().join(","))
                .collect();
            rows.sort();
        }
    }
}

/// The commits of the retire below, pinned
/// ([`super::index_option_tests::assert_cut_count`]).
const RETIRE_CUTS: usize = 105;

/// A retire cut at a commit of `context.db` and restarted ends in the
/// store an uninterrupted retire leaves: the cuts of one shard
/// ([`super::index_option_tests::shard_cuts`]).
async fn retire_cut_shard(shard: usize) {
    // A fixed clock for the write loop: batches grow by their bound alone,
    // so the run that counts the commits and every cut run make the same
    // commits, however fast the machine is. With the real clock a slower
    // run can take fewer, larger or more, smaller batches, and a cut meant
    // for the delete then lands after it (seen on a loaded Windows runner).
    let _clock = crate::move_in::tests::writer::fixed_clock(
        crate::move_in::tests::writer::Clock::Continue,
        1,
    );
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("base");
    fixture(&base);
    drop(host_seeding(&base, true)); // checkpoint and close both fixture stores.

    let reference_dir = root.path().join("reference");
    copy_fixture(&base, &reference_dir);
    let reference_host = open_host(&reference_dir);
    let commits = Arc::new(AtomicUsize::new(0));
    {
        let count = Arc::clone(&commits);
        let mut conn = reference_host.conn.lock().unwrap();
        let _ = conn.commit_hook(Some(move || {
            count.fetch_add(1, Ordering::SeqCst);
            false
        }));
    }
    let reference = Retire::new(
        super::support_tests::nothing_listed(),
        Arc::clone(&reference_host),
    );
    super::support_tests::delete_recorded(&reference, OLD).await;
    let total = commits.load(Ordering::SeqCst);
    {
        let mut conn = reference_host.conn.lock().unwrap();
        let _ = conn.commit_hook(None::<fn() -> bool>);
    }
    let key = SessionRef::new("runner", HARNESS, GONE);
    assert_eq!(
        state(&reference_host.conn.lock().unwrap()).as_deref(),
        Some("deleted")
    );
    assert!(
        total > 5,
        "the fixture must cross many commits, got {total}"
    );
    super::index_option_tests::assert_cut_count(
        "a_retire_cut_at_every_commit_restarts_to_the_same_completed_store",
        total,
        RETIRE_CUTS,
    );
    let mut expected = dump(&reference_host.conn.lock().unwrap());
    normalize(&mut expected);
    drop(reference_host);

    let cuts = super::index_option_tests::shard_cuts(RETIRE_CUTS, shard);
    eprintln!("Retire interruption: {total} context.db commit boundaries, cuts {cuts:?}");
    let mut spent = super::index_option_tests::CutTimes::default();
    for cut in cuts.clone() {
        let at = std::time::Instant::now();
        let dir = root.path().join(format!("cut-{cut}"));
        copy_fixture(&base, &dir);
        spent.copy += at.elapsed();
        let at = std::time::Instant::now();
        let host = open_host(&dir);
        spent.open += at.elapsed();
        let at = std::time::Instant::now();
        let seen = Arc::new(AtomicUsize::new(0));
        {
            let seen_hook = Arc::clone(&seen);
            let mut conn = host.conn.lock().unwrap();
            let _ = conn.commit_hook(Some(move || {
                seen_hook.fetch_add(1, Ordering::SeqCst) + 1 == cut
            }));
        }
        super::support_tests::delete_recorded(
            &Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host)),
            OLD,
        )
        .await;
        {
            let mut conn = host.conn.lock().unwrap();
            let _ = conn.commit_hook(None::<fn() -> bool>);
        }
        let decided = state(&host.conn.lock().unwrap());
        drop(host);
        spent.cut += at.elapsed();
        if decided.is_none() {
            // The decision's own commit rolled back: nothing was decided, so
            // a fresh round decides again rather than resume.
            assert_eq!(cut, 1, "unexpected pre-delete rollback at {cut}");
            continue;
        }
        assert_eq!(
            decided.as_deref(),
            Some("deleting"),
            "cut {cut}/{total}; this run reached {} commits",
            seen.load(Ordering::SeqCst)
        );

        let at = std::time::Instant::now();
        let restarted = open_host(&dir);
        spent.open += at.elapsed();
        let at = std::time::Instant::now();
        // host() adds no rows when they already exist; reopening is the process
        // boundary. settle restores a missing trigger before resume writes.
        {
            let mut conn = restarted.conn.lock().unwrap();
            crate::context_migrations::retire_114::settle(&mut conn).unwrap();
        }
        Retire::new(
            super::support_tests::nothing_listed(),
            Arc::clone(&restarted),
        )
        .resume()
        .await;
        spent.resume += at.elapsed();
        let at = std::time::Instant::now();
        assert_eq!(
            state(&restarted.conn.lock().unwrap()).as_deref(),
            Some("deleted"),
            "cut {cut}"
        );
        assert!(restarted.store.memory_context(&key).is_none(), "cut {cut}");
        let mut actual = dump(&restarted.conn.lock().unwrap());
        normalize(&mut actual);
        assert_eq!(actual, expected, "cut {cut}/{total}");
        spent.compare += at.elapsed();
    }
    spent.print("interruption_tests", cuts.len());
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_1() {
    retire_cut_shard(1).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_2() {
    retire_cut_shard(2).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_3() {
    retire_cut_shard(3).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_4() {
    retire_cut_shard(4).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_5() {
    retire_cut_shard(5).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_6() {
    retire_cut_shard(6).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_7() {
    retire_cut_shard(7).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_8() {
    retire_cut_shard(8).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_9() {
    retire_cut_shard(9).await;
}

#[tokio::test]
async fn a_retire_cut_at_every_commit_restarts_to_the_same_completed_store_10() {
    retire_cut_shard(10).await;
}

/// The explicit boundary after the last context.db commit and before the
/// sessions.db clear, which a context commit hook cannot represent.
#[tokio::test]
async fn a_retire_cut_between_the_stores_resumes_and_clears_sessions_db() {
    let dir = tempfile::tempdir().unwrap();
    let conn = super::fixture_tests::store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
    let key = SessionRef::new("runner", HARNESS, GONE);
    rows::insert(
        &conn,
        &Row {
            session: key.clone(),
            agent_id: OLD.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
    assert!(rows::begin_delete(&conn, GONE, OLD, 2).unwrap());
    let mut conn = conn;
    crate::retire::delete::delete_session(
        &mut conn,
        crate::retire::delete::Target {
            session: GONE,
            agent: OLD,
        },
    )
    .unwrap();
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &key);
    assert!(host.store.memory_context(&key).is_some());
    Retire::new(super::support_tests::nothing_listed(), Arc::clone(&host))
        .resume()
        .await;
    assert!(host.store.memory_context(&key).is_none());
    assert_eq!(
        state(&host.conn.lock().unwrap()).as_deref(),
        Some("deleted")
    );
}
