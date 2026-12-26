//! A revert takes summaries away. When `mc.db` can't delete their rows then,
//! each later job tries again. The next summary takes the first of their
//! numbers, so storing it deletes them at the latest.

use super::*;
use crate::context_db::damaged_summaries::tests::{allow, copies, refuse};

const REFUSE: &str = "CREATE TRIGGER refuse BEFORE DELETE ON compartments
    BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;";
const ALLOW: &str = "DROP TRIGGER refuse;";

struct Chat {
    session: Session,
    client: Client,
    settings: Settings,
    db: Arc<ContextDb>,
    _dir: tempfile::TempDir,
}

impl Chat {
    /// Twelve messages, the first six in summaries 0, 1 and 2.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap());
        let (mut session, client, _, _, settings) = fixture();
        session.db = Some(Arc::clone(&db));
        let entries: Vec<_> = (1..=12).map(|n| text(n, &format!("m{n}"))).collect();
        *client.entries.lock().unwrap() = entries.clone();
        session.index.extend_counted(entries, None);
        session.index_ready = true;
        for sequence in 0..3_i64 {
            let start = sequence * 2 + 1;
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                        start_message_id, end_message_id, title, content, p1, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'm' || ?4, 'm' || ?5, 'Old', 'Old', 'Old', 1)",
                    rusqlite::params![
                        session.key.session,
                        session.key.harness,
                        sequence,
                        start,
                        start + 1
                    ],
                )
            })
            .unwrap();
        }
        assert!(session.load_summaries());
        Self {
            session,
            client,
            settings,
            db,
            _dir: dir,
        }
    }

    fn sql(&self, sql: &str) {
        self.db
            .with_connection(|conn| conn.execute_batch(sql))
            .unwrap();
    }

    /// A job reverts the messages from `ordinal` on while no summary can be
    /// deleted.
    fn revert_undeleted(&mut self, ordinal: u64) {
        self.sql(REFUSE);
        self.session.invalidate_transcript_from(ordinal);
        self.session.finish_revert();
        self.sql(ALLOW);
    }

    /// The next run summarized messages `from` to `through`.
    async fn summarize(&mut self, from: u64, through: u64, now: i64) {
        self.summarize_as(from, through, now, None).await;
    }

    /// [`Self::summarize`], with the first turn's `publication`.
    async fn summarize_as(
        &mut self,
        from: u64,
        through: u64,
        now: i64,
        publication: Option<crate::summary::two_pass::turn_one::Publication>,
    ) {
        let entries = self.client.entries.lock().unwrap().clone();
        let compartment = serde_json::from_value(serde_json::json!({
            "sequence": self.session.summaries.last().map_or(0, |last| last.sequence + 1), "start_message": from, "end_message": through,
            "start_message_id": format!("m{from}"), "end_message_id": format!("m{through}"),
            "title": "New", "content": "New", "p1": "New"
        }))
        .unwrap();
        let summarized = run::Summarized {
            telemetry: None,
            validated: crate::summary::validate::ValidatedChunk {
                compartments: vec![compartment],
                ..Default::default()
            },
            source: run::PublicationSource::new(from, through + 1, &entries),
            publication,
            continuation: None,
        };
        self.session
            .summary_finished(&self.client, &self.settings, Ok(Some(summarized)), now)
            .await;
    }

    /// What `mc.db` holds: each summary's number and title.
    fn rows(&self) -> Vec<(i64, String)> {
        self.db
            .compartments(&self.session.key.harness, &self.session.key.session)
            .unwrap()
            .into_iter()
            .map(|row| (row.sequence, row.title))
            .collect()
    }

    /// [`Self::rows`], also of summaries that can't be decoded.
    fn titles(&self) -> Vec<(i64, String)> {
        self.db.with_connection(|conn| {
            conn.prepare("SELECT sequence, title FROM compartments ORDER BY sequence")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    /// The numbers of the summaries the session holds.
    fn held(&self) -> Vec<i64> {
        self.session
            .summaries
            .iter()
            .map(|summary| summary.sequence)
            .collect()
    }

    /// Start the session again from `saved`, as text, over the same `mc.db`.
    fn restart(&mut self, saved: &str) {
        let (mut session, _, _, _, _) = fixture();
        session.db = Some(Arc::clone(&self.db));
        assert!(session.load_summaries());
        session.restore(serde_json::from_str(saved).unwrap());
        self.session = session;
    }

    fn saved(&self) -> String {
        serde_json::to_string(&self.session.durable()).unwrap()
    }
}

fn rows(expected: &[(i64, &str)]) -> Vec<(i64, String)> {
    expected
        .iter()
        .map(|(sequence, title)| (*sequence, (*title).to_owned()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn the_next_summary_deletes_what_the_revert_could_not() {
    let mut chat = Chat::new();
    chat.revert_undeleted(4);
    assert_eq!(chat.held(), [0]);
    assert_eq!(chat.rows().len(), 3, "the delete failed");
    // Read from `mc.db` again, as after a quiet time: the revert stands.
    assert!(chat.session.load_summaries());
    assert_eq!(chat.held(), [0]);

    chat.summarize(3, 4, 100).await;
    assert!(!chat.session.has_pending_publication());
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New")]));
    assert_eq!(chat.held(), [0, 1]);
    chat.summarize(5, 6, 200).await;
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New"), (2, "New")]));
}

#[tokio::test(start_paused = true)]
async fn a_restart_does_not_bring_reverted_summaries_back() {
    let mut chat = Chat::new();
    chat.revert_undeleted(4);
    let saved = chat.saved();
    chat.restart(&saved);
    assert_eq!(chat.held(), [0]);
    chat.summarize(3, 4, 100).await;
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New")]));
}

/// The new summary is stored in one file and the end of the revert saved in
/// another, so a process can end in between.
#[tokio::test(start_paused = true)]
async fn a_restart_keeps_the_summary_that_replaced_a_reverted_one() {
    let mut chat = Chat::new();
    chat.revert_undeleted(4);
    let saved = chat.saved();
    chat.summarize(3, 4, 100).await;
    chat.restart(&saved);
    assert_eq!(chat.held(), [0, 1]);
    chat.summarize(5, 6, 200).await;
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New"), (2, "New")]));
}

#[tokio::test(start_paused = true)]
async fn a_later_revert_reaches_further_back() {
    for second_fails in [true, false] {
        let mut chat = Chat::new();
        chat.revert_undeleted(5);
        assert_eq!(chat.held(), [0, 1]);
        if second_fails {
            chat.revert_undeleted(3);
        } else {
            chat.session.invalidate_transcript_from(3);
            assert_eq!(chat.rows(), rows(&[(0, "Old")]), "both are deleted now");
            assert!(chat.session.durable().reverted_summaries.is_none());
        }
        chat.summarize(3, 4, 100).await;
        assert_eq!(
            chat.rows(),
            rows(&[(0, "Old"), (1, "New")]),
            "{second_fails}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_summary_that_cannot_be_stored_leaves_the_delete_owed() {
    let mut chat = Chat::new();
    chat.revert_undeleted(4);
    chat.sql(
        "CREATE TRIGGER full BEFORE INSERT ON compartments
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;",
    );
    chat.summarize(3, 4, 100).await;
    assert!(chat.session.has_pending_publication());
    assert_eq!(
        chat.rows(),
        rows(&[(0, "Old"), (1, "Old"), (2, "Old")]),
        "both happen or neither"
    );
    chat.sql("DROP TRIGGER full;");
    chat.session
        .retry_summary_publication(&chat.client, 200)
        .await;
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New")]));
}

/// The messages of a damaged newest summary count as not summarized, so they
/// are summarized again, and the new row needs the damaged one's number.
#[tokio::test(start_paused = true)]
async fn a_newest_summary_that_cannot_be_decoded_is_written_again() {
    let mut chat = Chat::new();
    chat.session.cut = Some(6);
    let saved = chat.saved();
    chat.sql("UPDATE compartments SET importance = 'private words' WHERE sequence = 2");
    let ((), log) = crate::test_log::logged(|| {
        chat.restart(&saved);
        assert!(chat.session.load_summaries());
    });
    assert_eq!(chat.held(), [0, 1]);
    assert_eq!(chat.session.cut, Some(4), "the cut covers only whole ones");
    assert_eq!(
        log.matches("a summary can't be decoded").count(),
        1,
        "{log}"
    );
    assert!(log.contains("summary_id=3"), "{log}");
    assert!(!log.contains("private words"), "no stored text is logged");

    chat.summarize(5, 6, 100).await;
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "Old"), (2, "New")]));
}

/// The next summary takes the damaged one's number, so its row goes. The file
/// is then the only place that still has its text.
#[tokio::test(start_paused = true)]
async fn a_damaged_summary_is_copied_to_a_file_before_the_next_one_replaces_it() {
    let mut chat = Chat::new();
    chat.sql(
        "UPDATE compartments SET importance = 'high', content = 'private words' WHERE sequence = 2",
    );
    assert!(chat.session.load_summaries());
    assert!(copies(&chat.db.path).is_empty(), "reading copies nothing");
    let capture = crate::test_log::capture();
    chat.summarize(5, 6, 100).await;
    let log = capture.text();
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "Old"), (2, "New")]));

    let kept = copies(&chat.db.path);
    assert_eq!(kept.len(), 1);
    let summaries = kept[0]["rows"].as_array().unwrap();
    assert_eq!(summaries.len(), 1);
    for (column, value) in [
        ("sequence", serde_json::json!({"integer": 2})),
        ("importance", serde_json::json!({"text": "high"})),
        ("content", serde_json::json!({"text": "private words"})),
    ] {
        assert_eq!(summaries[0][column], value, "{column}");
    }
    let texts: usize = summaries[0]
        .as_object()
        .unwrap()
        .values()
        .filter_map(|value| value["text"].as_str())
        .map(str::len)
        .sum();
    let line = log
        .lines()
        .find(|line| line.contains("were copied to a file"))
        .expect("the copy is logged");
    assert!(line.contains("summary_ids=3 "), "{line}");
    assert!(line.contains(&format!("text_bytes={texts} ")), "{line}");
    assert!(!log.contains("private words"), "no stored text is logged");
}

/// A session has each number once, so the new summary can't be stored beside
/// the damaged one. It is held, not lost, and stored once a copy succeeds.
#[tokio::test(start_paused = true)]
async fn a_damaged_summary_that_cannot_be_copied_is_not_deleted() {
    let mut chat = Chat::new();
    chat.sql(
        "UPDATE compartments SET importance = 'high', content = 'private words' WHERE sequence = 2",
    );
    assert!(chat.session.load_summaries());
    refuse(&chat.db.path);
    let capture = crate::test_log::capture();
    chat.summarize(5, 6, 100).await;
    let log = capture.text();
    assert!(chat.session.has_pending_publication());
    assert_eq!(chat.titles(), rows(&[(0, "Old"), (1, "Old"), (2, "Old")]));
    let held = log
        .lines()
        .find(|line| line.contains("holding validated summaries for the next job"))
        .expect("the held summary is logged");
    assert!(
        held.contains("could not be copied, so they are not deleted"),
        "{held}"
    );
    assert!(!log.contains("private words"), "no stored text is logged");

    allow(&chat.db.path);
    chat.session
        .retry_summary_publication(&chat.client, 200)
        .await;
    assert!(!chat.session.has_pending_publication());
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "Old"), (2, "New")]));
    assert_eq!(copies(&chat.db.path).len(), 1);
}

/// The number is taken only because the copy failed, and that can pass: the
/// same job tries again.
#[tokio::test(start_paused = true)]
async fn a_damaged_summary_whose_copy_fails_for_a_moment_costs_no_second_job() {
    let mut chat = Chat::new();
    chat.sql("UPDATE compartments SET importance = 'high' WHERE sequence = 2");
    assert!(chat.session.load_summaries());
    let path = chat.db.path.clone();
    refuse(&path);
    let room = async {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        allow(&path);
    };
    tokio::join!(chat.summarize(5, 6, 100), room);
    assert!(!chat.session.has_pending_publication());
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "Old"), (2, "New")]));
    assert_eq!(copies(&path).len(), 1);
}

/// Damaged numbers can leave the next one free.
#[tokio::test(start_paused = true)]
async fn a_damaged_summary_that_cannot_be_copied_stays_beside_one_with_another_number() {
    let mut chat = Chat::new();
    chat.sql("UPDATE compartments SET importance = 'high', sequence = 3 WHERE sequence = 2");
    assert!(chat.session.load_summaries());
    refuse(&chat.db.path);
    let capture = crate::test_log::capture();
    chat.summarize(5, 6, 100).await;
    let log = capture.text();
    assert!(!chat.session.has_pending_publication());
    assert_eq!(
        chat.titles(),
        rows(&[(0, "Old"), (1, "Old"), (2, "New"), (3, "Old")])
    );
    assert!(log.contains("stored beside damaged ones"), "{log}");
}

/// The person took back the messages of every summary from the reverted one
/// on. A whole summary of them is deleted without a copy, and so is a damaged.
#[tokio::test(start_paused = true)]
async fn a_damaged_summary_a_revert_took_is_not_copied() {
    let mut chat = Chat::new();
    chat.sql("UPDATE compartments SET importance = 'high' WHERE sequence = 2");
    assert!(chat.session.load_summaries());
    chat.revert_undeleted(4);
    chat.summarize(3, 4, 100).await;
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New")]));
    assert!(copies(&chat.db.path).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_damaged_summary_between_whole_ones_is_left_in_the_store() {
    let mut chat = Chat::new();
    // Too large for the member, though it is a number.
    chat.sql("UPDATE compartments SET importance = 99999999999 WHERE sequence = 1");
    assert!(chat.session.load_summaries());
    assert_eq!(chat.held(), [0, 2]);
    chat.summarize(7, 8, 100).await;
    assert_eq!(chat.held(), [0, 2, 3]);
    chat.sql("UPDATE compartments SET importance = 50 WHERE sequence = 1");
    assert_eq!(
        chat.rows(),
        rows(&[(0, "Old"), (1, "Old"), (2, "Old"), (3, "New")])
    );
}

#[tokio::test(start_paused = true)]
async fn the_next_job_deletes_what_the_revert_could_not() {
    let mut chat = Chat::new();
    chat.revert_undeleted(4);
    chat.session.app_projection.summaries_dirty = false;
    chat.session.finish_revert();
    assert_eq!(chat.rows(), rows(&[(0, "Old")]));
    assert!(chat.session.durable().reverted_summaries.is_none());
    assert!(
        chat.session.app_projection.summaries_dirty,
        "the apps are told to look again"
    );
    // A new summary with a reverted one's number is not deleted in its place.
    chat.summarize(3, 4, 100).await;
    chat.session.finish_revert();
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New")]));
}

#[tokio::test(start_paused = true)]
async fn a_store_that_cannot_be_written_is_asked_once_a_job() {
    let mut chat = Chat::new();
    chat.sql(REFUSE);
    let ((), log) = crate::test_log::logged(|| {
        chat.session.invalidate_transcript_from(5);
        chat.session.invalidate_transcript_from(3);
        chat.session.finish_revert();
    });
    let tries = |log: &str| log.matches("deleting reverted summaries failed").count();
    assert_eq!(tries(&log), 1, "{log}");
    let ((), log) = crate::test_log::logged(|| chat.session.finish_revert());
    assert_eq!(tries(&log), 1, "the next job tries again: {log}");
    chat.sql(ALLOW);
    chat.session.finish_revert();
    assert_eq!(chat.rows(), rows(&[(0, "Old")]), "both reverts");
}

/// A process can end after it stored the summary that replaced a reverted
/// one, and before it saved that. The next one learns it from the summaries.
#[tokio::test(start_paused = true)]
async fn nothing_is_deleted_before_the_summaries_are_read() {
    let mut chat = Chat::new();
    chat.revert_undeleted(4);
    let saved = chat.saved();
    chat.summarize(3, 4, 100).await;

    chat.sql("ALTER TABLE compartments RENAME TO hidden");
    let (mut session, _, _, _, _) = fixture();
    session.db = Some(Arc::clone(&chat.db));
    assert!(!session.load_summaries());
    session.restore(serde_json::from_str(&saved).unwrap());
    chat.session = session;
    chat.sql("ALTER TABLE hidden RENAME TO compartments");
    chat.session.finish_revert();
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New")]));
    assert!(chat.session.summaries_ready());
    chat.session.finish_revert();
    assert_eq!(chat.rows(), rows(&[(0, "Old"), (1, "New")]));
}

/// A run reads after the summaries it found when it started. When some of
/// them go while it runs, its own would be stored after a gap, and a cut at
/// its end would hide the messages in between.
#[tokio::test(start_paused = true)]
async fn a_summary_is_dropped_when_those_before_it_went_while_it_ran() {
    for dropped in [true, false] {
        let mut chat = Chat::new();
        chat.session.run_start = Some(RunStart {
            lift: None,
            emergency: false,
            through: chat.session.summarized_through(),
        });
        if dropped {
            chat.sql("DELETE FROM compartments WHERE sequence > 0;");
            assert!(chat.session.load_summaries());
        }
        // The run may start past messages that render nothing.
        chat.summarize(9, 10, 100).await;
        assert!(!chat.session.has_pending_publication());
        assert_eq!(chat.session.app.failures, u64::from(dropped));
        if dropped {
            assert_eq!(chat.rows(), rows(&[(0, "Old")]));
            assert_eq!(chat.held(), [0]);
        } else {
            assert_eq!(chat.held(), [0, 1, 2, 3]);
        }
    }
}

/// A commit can take effect and still report an error. The rows are there
/// then, so no later try can store them: the held summary is given up, the
/// session takes the stored ones, and the next summary follows them.
#[tokio::test(start_paused = true)]
async fn a_held_summary_that_was_stored_after_all_blocks_no_later_one() {
    let mut chat = Chat::new();
    chat.sql(
        "CREATE TRIGGER full BEFORE INSERT ON compartments
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;",
    );
    chat.summarize(7, 8, 100).await;
    assert!(chat.session.has_pending_publication());
    chat.sql(
        "DROP TRIGGER full;
         INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
             start_message_id, end_message_id, title, content, p1, created_at)
         SELECT session_id, harness, 3, 7, 8, 'm7', 'm8', 'New', 'New', 'New', 100
           FROM compartments WHERE sequence = 0;",
    );
    chat.session
        .retry_summary_publication(&chat.client, 200)
        .await;
    assert!(!chat.session.has_pending_publication());
    assert_eq!(chat.held(), [0, 1, 2, 3]);
    assert!(chat.session.summary_unshown);
    chat.summarize(9, 10, 300).await;
    assert_eq!(chat.held(), [0, 1, 2, 3, 4]);
    assert_eq!(chat.rows().len(), 5);
}

/// A store that is full or busy for a moment costs no summary and no second
/// job: the same job tries again.
#[tokio::test(start_paused = true)]
async fn a_summary_the_store_refused_for_a_moment_is_stored_by_the_same_job() {
    let mut chat = Chat::new();
    chat.sql(
        "CREATE TRIGGER full BEFORE INSERT ON compartments
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;",
    );
    let db = Arc::clone(&chat.db);
    let room = async {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        db.with_connection(|conn| conn.execute_batch("DROP TRIGGER full;"))
            .unwrap();
    };
    tokio::join!(chat.summarize(7, 8, 100), room);
    assert!(!chat.session.has_pending_publication());
    assert_eq!(chat.held(), [0, 1, 2, 3]);
    assert_eq!(chat.session.app.failures, 0);
}

/// The numbers are unique for a chat id across harnesses, and this chat reads
/// only its own harness's rows. A summary whose number another harness holds
/// stays held: every further run would be paid for and fail as this one did.
#[tokio::test(start_paused = true)]
async fn a_summary_whose_number_another_harness_holds_stays_held() {
    let mut chat = Chat::new();
    chat.sql(
        "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
             start_message_id, end_message_id, title, content, p1, created_at)
         SELECT session_id, 'another-harness', 3, 7, 8, 'm7', 'm8', 'Other', 'Other', 'Other', 1
           FROM compartments WHERE sequence = 0;",
    );
    chat.summarize(7, 8, 100).await;
    assert!(chat.session.has_pending_publication());
    for now in [200, 300] {
        chat.session
            .retry_summary_publication(&chat.client, now)
            .await;
        assert!(chat.session.has_pending_publication());
    }
    assert_eq!(chat.session.app.failures, 0, "no run was thrown away");
    assert_eq!(chat.held(), [0, 1, 2]);

    // Once the number is free, the summary that was paid for is stored.
    chat.sql("DELETE FROM compartments WHERE harness = 'another-harness';");
    chat.session
        .retry_summary_publication(&chat.client, 400)
        .await;
    assert!(!chat.session.has_pending_publication());
    assert_eq!(chat.held(), [0, 1, 2, 3]);
}

/// A first turn whose send was released, or whose publication is over, can
/// never store its summary. It is given up at once, and a later run
/// summarizes the messages.
#[tokio::test(start_paused = true)]
async fn a_summary_whose_publication_is_over_is_given_up() {
    use crate::summary::two_pass::turn_one::{Publication, Send};

    for (state, commit_order) in [("revoked", "NULL"), ("dispatched", "1")] {
        let mut chat = Chat::new();
        chat.sql(&format!(
            "INSERT INTO memory_publications (publication_id, project_path, source_session_id, commit_order)
             VALUES ('pub', 'own', 's', {commit_order});
             INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt,
                 stage, session_id, carrier, state, request_json, started_at)
             VALUES ('key', 'own', 'pub', 1, 'turn_one', 's', 'child', '{state}', '{{}}', 1);"
        ));
        let publication = Publication {
            send: Send {
                publication_id: "pub".into(),
                run_attempt: 1,
                stage_key: "key".into(),
                chunk: (7, 8),
            },
            project: "own".into(),
            session: "s".into(),
            blocks: Vec::new(),
            candidates: Vec::new(),
        };
        chat.summarize_as(7, 8, 100, Some(publication)).await;
        assert!(!chat.session.has_pending_publication(), "{state}");
        assert_eq!(chat.session.app.failures, 1, "{state}");
        assert_eq!(chat.held(), [0, 1, 2], "{state}");
        assert_eq!(chat.rows().len(), 3, "{state}");
        chat.summarize(7, 8, 200).await;
        assert_eq!(chat.held(), [0, 1, 2, 3], "{state}");
    }
}
