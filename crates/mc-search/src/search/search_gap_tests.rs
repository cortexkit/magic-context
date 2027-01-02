use super::*;
use crate::search::{self, messages};
use serde_json::{json, Value};

fn refusal(detail: Value) -> ClientError {
    let mut error = ClientError::refused("sealed_part_unreadable", "the page can't be read");
    error.detail = Some(detail);
    error
}

fn seal(f: &Fixture, first: u64, through: u64, reason: &str) {
    f.client.seal(first..=through, reason);
}

fn index_state(f: &Fixture) -> (i64, Vec<Gap>, Vec<i64>) {
    let conn = Connection::open(&f.path).unwrap();
    let source = conn
        .prepare("SELECT message_ordinal FROM message_history_source ORDER BY message_ordinal")
        .unwrap()
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    (
        messages::watermark(&conn, &f.key.session).unwrap(),
        search_gaps::read(&conn, &f.key.session).unwrap(),
        source,
    )
}

fn gap(first: u64, through: u64, reason: Reason) -> Gap {
    Gap {
        first,
        through,
        reason,
    }
}

#[tokio::test]
async fn disconnect_leaves_a_sealed_gap_for_the_next_setup() {
    use std::sync::atomic::AtomicBool;

    let f = Fixture::new(4);
    seal(&f, 1, 2, "missing");
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    let skipped = (4, vec![gap(1, 2, Reason::Missing)], vec![3, 4]);
    assert_eq!(index_state(&f), skipped);
    let reads = f.client.reads.load(Ordering::SeqCst);

    f.client.restore_sealed_parts();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    *f.client.pause.lock().unwrap() = Some(release.clone());
    let open = Arc::new(AtomicBool::new(true));
    let connected = open.clone();
    let admit: Arc<Admit> = Arc::new(move || connected.load(Ordering::SeqCst));
    worker.mark_when(&f.key, f.client.mark(None), true, admit.clone());
    tokio::time::timeout(Duration::from_secs(120), f.client.started.notified())
        .await
        .expect("the indexer reached the gap read");
    open.store(false, Ordering::SeqCst);
    release.add_permits(2);
    worker.idle(&f.key).await.unwrap();
    assert_eq!(f.client.reads.load(Ordering::SeqCst), reads + 1);
    assert_eq!(index_state(&f), skipped);

    *f.client.pause.lock().unwrap() = None;
    open.store(true, Ordering::SeqCst);
    worker.mark_when(&f.key, f.client.mark(None), true, admit);
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(4);
    assert!(index_state(&f).1.is_empty());
}

#[tokio::test]
async fn each_lasting_reason_skips_a_part_and_indexes_the_next_one() {
    for (code, reason) in [
        ("missing", Reason::Missing),
        ("damaged", Reason::Damaged),
        ("unsupported", Reason::Unsupported),
        ("mismatch", Reason::Mismatch),
    ] {
        let f = Fixture::new(4);
        seal(&f, 1, 2, code);
        let worker = f.worker();
        worker.mark(&f.key, f.client.mark(None));
        worker.idle(&f.key).await.unwrap();
        assert_eq!(index_state(&f), (4, vec![gap(1, 2, reason)], vec![3, 4]));
        assert_eq!(
            f.client.read_ranges.lock().unwrap().as_slice(),
            &[(None, Some(4)), (Some(2), Some(2))]
        );
    }
}

/// The newest entries come with the notice. A part that ends among them must
/// not keep them out of the index.
#[tokio::test]
async fn a_lost_part_never_hides_entries_that_came_with_the_notice() {
    let f = Fixture::new(6);
    seal(&f, 1, 5, "missing");
    let mut mark = f.client.mark(None);
    mark.entries = Arc::new(f.client.entries.lock().unwrap()[3..].to_vec());
    let worker = f.worker();
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    assert_eq!(
        index_state(&f),
        (6, vec![gap(1, 3, Reason::Missing)], vec![4, 5, 6])
    );
}

#[tokio::test]
async fn an_untrusted_refusal_stays_dirty_and_retries_the_same_page() {
    let f = Fixture::new(4);
    let worker = f.worker();
    let mut misleading_code = refusal(json!({"through": 2, "reason": "missing"}));
    misleading_code.code = Some("other_refusal".into());
    misleading_code.message = "sealed_part_unreadable through=2 missing".into();
    let refusals = [
        refusal(json!({"through": 2, "reason": "key_unavailable"})),
        refusal(json!({"through": 2, "reason": "io"})),
        refusal(json!({"through": 2, "reason": "unrecognized"})),
        refusal(json!({"through": 2})),
        refusal(json!({"reason": "missing"})),
        refusal(json!({"through": 0, "reason": "missing"})),
        refusal(json!({"through": 5, "reason": "missing"})),
        refusal(json!({"through": "2", "reason": "missing"})),
        misleading_code,
    ];
    let count = refusals.len();
    for error in refusals {
        *f.client.sealed.lock().unwrap() = vec![(1..=2, error)];
        worker.mark(&f.key, f.client.mark(None));
        worker.idle(&f.key).await.unwrap_err();
        assert_eq!(index_state(&f), (0, vec![], vec![]));
    }
    assert_eq!(
        f.client.read_ranges.lock().unwrap().as_slice(),
        vec![(None, Some(4)); count]
    );
    f.client.restore_sealed_parts();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    f.assert_rows(4);
}

#[tokio::test]
async fn neighboring_skips_merge_by_reason_and_notices_do_not_log_them_again() {
    let f = Fixture::new(8);
    seal(&f, 1, 2, "missing");
    seal(&f, 3, 4, "missing");
    seal(&f, 5, 6, "damaged");
    let observer = WorkObserver {
        log: crate::test_log::ThreadLog::new(),
        started: Arc::default(),
    };
    OBSERVE_NEXT_WORKER.with_borrow_mut(|next| {
        assert!(next.replace(observer.clone()).is_none());
    });
    let worker = f.worker();
    for _ in 0..3 {
        worker.mark(&f.key, f.client.mark(None));
        worker.idle(&f.key).await.unwrap();
    }
    assert_eq!(
        index_state(&f),
        (
            8,
            vec![gap(1, 4, Reason::Missing), gap(5, 6, Reason::Damaged)],
            vec![7, 8]
        )
    );
    let log = observer.log.text();
    assert_eq!(
        log.matches("search indexing skipped an unreadable sealed part")
            .count(),
        3,
        "{log}"
    );
    assert!(
        !log.contains("updating the background search index failed"),
        "{log}"
    );
}

#[tokio::test]
async fn restart_after_a_committed_skip_reads_the_next_page_not_the_gap() {
    let f = Fixture::new(6);
    seal(&f, 1, 4, "missing");
    f.client.fail_read.store(2, Ordering::SeqCst);
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    assert!(worker
        .idle(&f.key)
        .await
        .unwrap_err()
        .contains("injected read failure"));
    assert_eq!(
        index_state(&f),
        (4, vec![gap(1, 4, Reason::Missing)], vec![])
    );
    drop(worker);

    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    assert_eq!(
        index_state(&f),
        (6, vec![gap(1, 4, Reason::Missing)], vec![5, 6])
    );
    assert_eq!(
        f.client.read_ranges.lock().unwrap().as_slice(),
        &[(None, Some(6)), (Some(4), Some(2))]
    );
}

fn answer(f: &Fixture, session: &str, query: &str, source: &str) -> String {
    let mut conn = Connection::open(&f.path).unwrap();
    let scope = search::Scope {
        harness: &f.key.harness,
        session,
        project: None,
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen: &Default::default(),
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    };
    search::run(
        &mut conn,
        &scope,
        &json!({"query":query,"sources":[source]}),
    )
    .unwrap()
}

#[tokio::test]
async fn search_names_the_unreadable_ranges_with_or_without_hits() {
    let f = Fixture::new(1_208);
    seal(&f, 1, 1203, "missing");
    seal(&f, 1204, 1204, "damaged");
    seal(&f, 1206, 1207, "missing");
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.limits.page_entries = Some(1);
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    let expected = "Messages 1 to 1,204; 1,206 to 1,207 of this chat can't be searched on this computer, because their stored copy can't be read.";
    let hit = answer(&f, &f.key.session, "searchable", "message");
    assert!(hit.contains("Found 2 results"), "{hit}");
    assert!(hit.lines().any(|line| line == expected), "{hit}");
    let miss = answer(&f, &f.key.session, "zoological", "message");
    assert!(miss.starts_with("No hidden results found"), "{miss}");
    assert!(miss.lines().any(|line| line == expected), "{miss}");
    assert!(!answer(&f, "other-chat", "searchable", "message").contains("stored copy"));
    assert!(!answer(&f, &f.key.session, "searchable", "note").contains("stored copy"));
}

#[tokio::test]
async fn setup_only_probes_one_message_and_rebuilds_if_it_is_restored() {
    let f = Fixture::new(6);
    seal(&f, 3, 4, "missing");
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.limits.page_entries = Some(2);
    worker.mark_setup(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    let skipped = (6, vec![gap(3, 4, Reason::Missing)], vec![1, 2, 5, 6]);
    assert_eq!(index_state(&f), skipped);
    assert!(answer(&f, &f.key.session, "searchable", "message").contains("Messages 3 to 4"));
    f.client.read_ranges.lock().unwrap().clear();

    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    assert!(f.client.read_ranges.lock().unwrap().is_empty());

    worker.mark_setup(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    assert_eq!(index_state(&f), skipped);
    assert_eq!(
        *f.client.read_ranges.lock().unwrap(),
        vec![(Some(2), Some(1))]
    );
    f.client.read_ranges.lock().unwrap().clear();
    f.client.restore_sealed_parts();

    worker.mark_setup(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    assert_eq!(
        *f.client.read_ranges.lock().unwrap(),
        vec![(Some(2), Some(1)), (Some(3), Some(1))]
    );
    assert_eq!(index_state(&f), (6, vec![], vec![1, 2, 3, 4, 5, 6]));
    assert!(!answer(&f, &f.key.session, "searchable", "message").contains("stored copy"));
}

#[tokio::test]
async fn setup_rotates_across_missing_ranges_even_when_the_worker_restarts() {
    let update = |f: &Fixture| {
        f.client.entries.lock().unwrap()[6..8].clone_from_slice(&entries(9, "riverbank")[6..8]);
        seal(f, 1, 2, "missing");
        seal(f, 4, 5, "missing");
    };
    let fresh = Fixture::new(9);
    update(&fresh);
    let mut mark = fresh.client.mark(None);
    mark.limits.page_entries = Some(1);
    let worker = fresh.worker();
    worker.mark(&fresh.key, mark);
    worker.idle(&fresh.key).await.unwrap();
    let expected = index_state(&fresh);
    let query = "riverbank";
    let fresh_search = answer(&fresh, &fresh.key.session, query, "message");
    assert!(fresh_search.contains("Found 2 results"), "{fresh_search}");

    for starting_second in 0..3 {
        let f = Fixture::new(9);
        update(&f);
        seal(&f, 7, 8, "damaged");
        let mut mark = f.client.mark(None);
        mark.limits.page_entries = Some(1);
        let worker = f.worker();
        worker.mark(&f.key, mark);
        worker.idle(&f.key).await.unwrap();
        assert_eq!(
            index_state(&f),
            (
                9,
                vec![
                    gap(1, 2, Reason::Missing),
                    gap(4, 5, Reason::Missing),
                    gap(7, 8, Reason::Damaged)
                ],
                vec![3, 6, 9]
            )
        );
        drop(worker);
        f.client.restore_sealed_parts();
        seal(&f, 1, 2, "missing");
        seal(&f, 4, 5, "missing");

        for seconds in starting_second..starting_second + 3 {
            f.client.read_ranges.lock().unwrap().clear();
            let worker = f.worker();
            worker.enqueue(&f.key, f.client.mark(None), Some(seconds));
            worker.idle(&f.key).await.unwrap();
            let reads = f.client.read_ranges.lock().unwrap();
            // After at most two one-message probes, the only other read
            // can be the second message in the recovered range.
            assert!(!reads.is_empty());
            assert!(
                reads.iter().filter(|(after, _)| *after != Some(7)).count() <= 2,
                "{reads:?}"
            );
            if index_state(&f) == expected {
                break;
            }
        }
        assert_eq!(index_state(&f), expected, "started at {starting_second}");
        assert_eq!(answer(&f, &f.key.session, query, "message"), fresh_search);
        assert_eq!(dated_rows(&f), dated_rows(&fresh));
    }
}

fn dated_rows(f: &Fixture) -> Vec<(i64, i64, String)> {
    Connection::open(&f.path)
        .unwrap()
        .prepare(
            "SELECT map.message_ordinal, map.message_time_ms, fts.content
             FROM message_fts_rowid_map map JOIN message_history_fts fts ON fts.rowid=map.fts_rowid
             ORDER BY map.message_ordinal",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn repairing_one_range_does_not_read_through_or_erase_a_later_gap() {
    let f = Fixture::new(8);
    seal(&f, 3, 4, "damaged");
    seal(&f, 6, 7, "missing");
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.limits.page_entries = Some(1);
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    f.client.restore_sealed_parts();
    seal(&f, 6, 7, "missing");
    f.client.read_ranges.lock().unwrap().clear();

    worker.enqueue(&f.key, f.client.mark(None), Some(0));
    worker.idle(&f.key).await.unwrap();
    assert_eq!(
        *f.client.read_ranges.lock().unwrap(),
        [(Some(2), Some(1)), (Some(3), Some(1))]
    );
    assert_eq!(
        index_state(&f),
        (8, vec![gap(6, 7, Reason::Missing)], vec![1, 2, 3, 4, 5, 8])
    );
}

#[tokio::test]
async fn setup_repairs_a_readable_prefix_of_a_gap_even_if_the_wider_read_fails() {
    let f = Fixture::new(8);
    seal(&f, 3, 4, "missing");
    seal(&f, 5, 6, "missing");
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.limits.page_entries = Some(1);
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    assert_eq!(index_state(&f).1, [gap(3, 6, Reason::Missing)]);
    f.client.restore_sealed_parts();
    seal(&f, 5, 6, "missing");
    f.client.read_ranges.lock().unwrap().clear();

    worker.enqueue(&f.key, f.client.mark(None), Some(0));
    worker.idle(&f.key).await.unwrap();
    assert_eq!(
        index_state(&f),
        (8, vec![gap(5, 6, Reason::Missing)], vec![1, 2, 3, 4, 7, 8])
    );
    assert!(f
        .client
        .read_ranges
        .lock()
        .unwrap()
        .windows(2)
        .any(|reads| reads == [(Some(3), Some(3)), (Some(3), Some(1))]));
}

#[tokio::test]
async fn a_restored_page_cannot_supply_an_entry_beyond_the_recorded_range() {
    let f = Fixture::new(5);
    let range = gap(2, 3, Reason::Missing);
    let limits = f.client.mark(None).limits;
    let reader = BatchReader {
        client: f.client.as_ref(),
        admit: None,
    };
    let page = read_gap_page(&reader, &f.key, limits, range, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        page.iter().map(|entry| entry.ordinal).collect::<Vec<_>>(),
        [2, 3]
    );
    // Even when the read's limit would allow a third row, a contiguous page
    // ending at 4 must not be handed to the writer for repair of 2 through 3.
    assert!(read_gap_page(&reader, &f.key, limits, range, 3)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        f.client.read_ranges.lock().unwrap().as_slice(),
        &[(Some(1), Some(2)), (Some(1), Some(3))]
    );
}

#[tokio::test]
async fn a_read_from_an_older_gap_record_cannot_replace_the_current_index() {
    let f = Fixture::new(6);
    seal(&f, 3, 4, "missing");
    let worker = f.worker();
    let mut mark = f.client.mark(None);
    mark.limits.page_entries = Some(1);
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();
    drop(worker);
    let before = index_state(&f);
    assert_eq!(before.1, [gap(3, 4, Reason::Missing)]);

    // The stale reader had scheduled a wider range. The already-indexed
    // fifth row is different in its buffer and must not be written back.
    let stale = entries(5, "obsoletevoice");
    let mut conn = Connection::open(&f.path).unwrap();
    let generation = messages::IndexGeneration::default();
    let outcome = messages::restore_gap_page(
        &mut conn,
        &generation,
        &f.key,
        gap(3, 5, Reason::Missing),
        &stale[2..],
    )
    .unwrap();
    assert!(
        outcome.is_none(),
        "a changed range must cancel repair: {outcome:?}"
    );
    assert_eq!(index_state(&f), before);
    let reply = answer(&f, &f.key.session, "obsoletevoice", "message");
    assert!(reply.starts_with("No hidden results found"), "{reply}");
}

#[tokio::test]
async fn undo_below_inside_and_above_a_gap_updates_its_record() {
    for (from, gaps, rows) in [
        (2, vec![], vec![1]),
        (5, vec![gap(3, 4, Reason::Missing)], vec![1, 2]),
        (8, vec![gap(3, 6, Reason::Missing)], vec![1, 2, 7]),
    ] {
        let f = Fixture::new(9);
        seal(&f, 3, 6, "missing");
        let worker = f.worker();
        let mut mark = f.client.mark(None);
        mark.limits.page_entries = Some(2);
        worker.mark(&f.key, mark);
        worker.idle(&f.key).await.unwrap();
        assert_eq!(
            index_state(&f),
            (9, vec![gap(3, 6, Reason::Missing)], vec![1, 2, 7, 8, 9])
        );

        f.client.entries.lock().unwrap().truncate(from - 1);
        worker.mark(&f.key, f.client.mark(Some(from as u64)));
        worker.idle(&f.key).await.unwrap();
        assert_eq!(index_state(&f), (from as i64 - 1, gaps, rows));
    }
}

#[tokio::test]
async fn reconcile_does_not_make_part_of_a_recorded_gap_searchable() {
    let f = Fixture::new(4);
    seal(&f, 1, 2, "missing");
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();

    // The runner's cached window now includes the last message of the gap.
    let mut mark = f.client.mark(None);
    mark.base = 2;
    mark.reconcile = Some(2);
    mark.entries = Arc::new(entries(4, "refreshed").split_off(1));
    worker.mark(&f.key, mark);
    worker.idle(&f.key).await.unwrap();

    let hit = answer(&f, &f.key.session, "refreshed", "message");
    assert!(hit.contains("Found 2 results"), "{hit}");
    assert!(hit.contains("Messages 1 to 2"), "{hit}");
}

#[tokio::test]
async fn skipped_messages_do_not_dilute_probe_ranking() {
    let f = Fixture::new(130);
    seal(&f, 1, 128, "missing");
    {
        let mut transcript = f.client.entries.lock().unwrap();
        for (number, word) in [(129, "watermelon"), (130, "pomegranate")] {
            transcript[number as usize - 1] = Entry::new(
                number,
                format!("fruit-{number}"),
                Role::User,
                number,
                vec![Part::new("text", PartBody::Text { text: word.into() })],
            );
        }
    }
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();

    let conn = Connection::open(&f.path).unwrap();
    let name = crate::storage_name::StorageName::own(&f.key.harness, &f.key.session);
    let hits = messages::search(
        &conn,
        &name,
        &messages::Query {
            text: "watermelon",
            limit: 2,
            probes: &["pomegranate".into()],
            dates: None,
            visible: None,
        },
        i64::MAX,
        true,
        &messages::Reach::Mapped,
    );
    // A probe that matches half the searchable chat should not outrank the query.
    assert_eq!(
        hits.iter().map(|hit| hit.number).collect::<Vec<_>>(),
        [129, 130]
    );
}

#[tokio::test]
async fn replacing_the_index_boundary_shortens_the_reported_gap() {
    let f = Fixture::new(4);
    seal(&f, 1, 4, "missing");
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();

    let mut conn = Connection::open(&f.path).unwrap();
    messages::index(
        &mut conn,
        &f.key.harness,
        &f.key.session,
        &entries(5, "replacement")[3..],
    )
    .unwrap();

    let hit = answer(&f, &f.key.session, "replacement", "message");
    assert!(hit.contains("Found 2 results"), "{hit}");
    assert!(hit.contains("Messages 1 to 3"), "{hit}");
}

#[tokio::test]
async fn forgetting_a_suffix_removes_its_gap_from_search_answers() {
    let f = Fixture::new(4);
    seal(&f, 1, 2, "missing");
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();
    let before = answer(&f, &f.key.session, "searchable", "message");
    assert!(before.contains("Messages 1 to 2"), "{before}");

    let mut conn = Connection::open(&f.path).unwrap();
    messages::forget_from(&mut conn, &f.key.harness, &f.key.session, 1).unwrap();
    let miss = answer(&f, &f.key.session, "searchable", "message");
    assert!(!miss.contains("stored copy"), "{miss}");
    assert!(miss.starts_with("No results found"), "{miss}");
}
