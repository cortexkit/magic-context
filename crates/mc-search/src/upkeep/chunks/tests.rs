use super::test_support::{
    compartment, database, endpoint, endpoint_replies, looked, restart, row_dump, Reply,
};
use super::*;
use std::sync::Arc;

const TEST_BUDGET: Budget = Budget {
    summaries: 5,
    time: Duration::from_secs(30),
};

/// An upkeep round at a time when the summaries behind the position are looked
/// at again.
async fn upkeep(
    db: &ContextDb,
    provider: Option<Provider>,
    owned: &(impl Fn() -> Vec<(String, String)> + Sync),
) -> Report {
    let at = provider
        .as_ref()
        .and_then(|provider| ROUNDS.get(db, "project", &provider.chunk_model_id()))
        .and_then(|rounds| rounds.lapped)
        .map_or(1234, |lap| lap + FULL_LAP_MS);
    run_project_scoped(
        db,
        "project",
        Path::new("."),
        &Plan {
            memory: false,
            embedding: provider,
            git: None,
        },
        &|| at,
        owned,
    )
    .await
}

#[tokio::test]
async fn session_history_never_reaches_the_embedding_provider() {
    let (_dir, db) = database();
    let clean = compartment(&db, "quick-chat", "Private quick chat");
    let ordinary = compartment(&db, "ordinary-chat", "Normal project history");
    db.with_connection(|conn| conn.execute(
        "INSERT INTO session_meta (harness, session_id, is_subagent) VALUES ('opencode', 'quick-chat', ?1)",
        [crate::preset::HistorySource::CleanSlate.column_value()],
    ).unwrap());
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let report = upkeep(&db, Some(provider), &|| {
        vec![
            ("opencode".into(), "quick-chat".into()),
            ("opencode".into(), "ordinary-chat".into()),
        ]
    })
    .await;
    assert_eq!(report.chunk_summaries_embedded, 1);
    assert_eq!(inputs.lock().unwrap().len(), 1);
    assert!(row_dump(&db, clean).is_empty());
    assert!(!row_dump(&db, ordinary).is_empty());
}

#[tokio::test]
async fn chunk_drain_budget_counts_attempts_not_just_saves() {
    let (_dir, db) = database();
    let first = compartment(&db, "first", "Waits for the next round.");
    let second = compartment(&db, "second", "Gets a vector.");
    let third = compartment(&db, "third", "No vector returned.");
    let owned = || {
        ["first", "second", "third"]
            .map(|s| ("opencode".into(), s.into()))
            .to_vec()
    };
    let mut replies = [Reply::Empty, Reply::Complete].into_iter();
    let (provider, inputs) =
        endpoint_replies(move || replies.next().unwrap_or(Reply::Complete)).await;
    let budget = Budget {
        summaries: 2,
        ..TEST_BUDGET
    };
    let report = drain(
        &db,
        "project",
        &provider,
        &|| 1,
        &owned,
        budget,
        Instant::now,
    )
    .await
    .unwrap();
    assert_eq!(report.stop, ChunkStop::Budget);
    assert!(report.backlog, "the way down has an unvisited summary");
    assert_eq!(report.summaries, 1);
    assert_eq!(inputs.lock().unwrap().len(), 2);
    assert!(row_dump(&db, third).is_empty());
    assert_eq!(row_dump(&db, second).len(), 1);
    assert!(row_dump(&db, first).is_empty());
    assert_eq!(looked(&db, "project"), [(second, third)]);

    let report = drain(
        &db,
        "project",
        &provider,
        &|| 2,
        &owned,
        budget,
        Instant::now,
    )
    .await
    .unwrap();
    assert_eq!(report.stop, ChunkStop::Done);
    assert!(!report.backlog);
    assert_eq!(row_dump(&db, first).len(), 1);
    assert!(row_dump(&db, third).is_empty());
}

#[tokio::test]
async fn chunk_drain_deadline_stops_before_next_summary() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, db) = database();
    let first = compartment(&db, "first", "Must not be sent.");
    let second = compartment(&db, "second", "Already in flight at the deadline.");
    let owned = || {
        vec![
            ("opencode".into(), "first".into()),
            ("opencode".into(), "second".into()),
        ]
    };
    let elapsed = Arc::new(AtomicBool::new(false));
    let after_request = Arc::clone(&elapsed);
    let (provider, inputs) = endpoint(Box::new(move || {
        after_request.store(true, Ordering::SeqCst)
    }))
    .await;
    let start = Instant::now();
    let now = || {
        if elapsed.load(Ordering::SeqCst) {
            start + TEST_BUDGET.time
        } else {
            start
        }
    };
    let report = drain(&db, "project", &provider, &|| 1, &owned, TEST_BUDGET, now)
        .await
        .unwrap();
    assert_eq!(report.stop, ChunkStop::Deadline);
    assert!(report.backlog, "the way down ended on its deadline");
    assert_eq!(report.summaries, 1);
    assert_eq!(inputs.lock().unwrap().len(), 1);
    assert_eq!(row_dump(&db, second).len(), 1);
    assert!(row_dump(&db, first).is_empty());
    assert_eq!(looked(&db, "project"), [(second, second)]);
}

#[tokio::test]
async fn unindexed_summaries_at_the_deadline_are_not_a_backlog() {
    let (_dir, db) = database();
    db.with_connection(|conn| {
        conn.execute("DELETE FROM message_fts_rowid_map_backfill_state", [])
            .unwrap();
    });
    for sequence in 0..3 {
        summary_of_ten(&db, "unindexed", sequence, "Waiting for messages");
    }
    message(&db, "unindexed", 1, "Only the start has been indexed.");
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let owned = || vec![("opencode".into(), "unindexed".into())];
    let start = Instant::now();
    let reads = std::cell::Cell::new(0);
    let report = drain(
        &db,
        "project",
        &provider,
        &|| 1,
        &owned,
        TEST_BUDGET,
        || {
            reads.set(reads.get() + 1);
            if reads.get() < 4 {
                start
            } else {
                start + TEST_BUDGET.time
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(report.stop, ChunkStop::Deadline);
    assert_eq!(report.windows, 0);
    assert!(!report.backlog);
    assert!(inputs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn open_summaries_in_a_resting_lap_do_not_start_catch_up() {
    let (_dir, db) = database();
    for chat in ["first", "second", "third"] {
        compartment(&db, chat, "Could get its vector later.");
    }
    let owned = || {
        ["first", "second", "third"]
            .map(|s| ("opencode".into(), s.into()))
            .to_vec()
    };
    // Keep the endpoint healthy while leaving some summaries open. Three
    // unusable replies in a row would trip the HTTP provider's circuit.
    let mut replies = [Reply::Empty, Reply::Complete, Reply::Empty].into_iter();
    let (provider, _) = endpoint_replies(move || replies.next().unwrap_or(Reply::Complete)).await;
    let first = drain(
        &db,
        "project",
        &provider,
        &|| 1,
        &owned,
        TEST_BUDGET,
        Instant::now,
    )
    .await
    .unwrap();
    assert_eq!(first.stop, ChunkStop::Done);
    assert_eq!(first.summaries, 1);
    let one = Budget {
        summaries: 1,
        ..TEST_BUDGET
    };
    let retry = drain(&db, "project", &provider, &|| 2, &owned, one, Instant::now)
        .await
        .unwrap();
    assert_eq!(retry.stop, ChunkStop::Budget);
    assert_eq!(retry.summaries, 1);
    assert!(
        !retry.backlog,
        "retrying a resting lap only runs on the full cadence"
    );
}

/// A summary the endpoint can't take keeps only itself from getting vectors,
/// however many there are in the history. An endpoint that takes nothing gets
/// three requests a round.
#[tokio::test]
async fn a_summary_the_endpoint_refuses_does_not_end_the_round() {
    for (refused, stop, embedded) in [
        (vec![0, 2, 3], ChunkStop::Done, vec![0, 3]),
        (vec![0, 1, 2], ChunkStop::Refusal, vec![]),
    ] {
        let (_dir, db) = database();
        let names = ["first", "second", "third", "fourth", "fifth"];
        let ids = names.map(|name| compartment(&db, name, &format!("The {name} summary.")));
        let owned = || names.map(|s| ("opencode".into(), s.into())).to_vec();
        let (asked, answers) = (Arc::new(Mutex::new(0)), refused.clone());
        let count = asked.clone();
        let (provider, _) = endpoint_replies(move || {
            let mut asked = count.lock().unwrap();
            *asked += 1;
            if answers.contains(&(*asked - 1)) {
                Reply::TooLong
            } else {
                Reply::Complete
            }
        })
        .await;
        let budget = Budget {
            summaries: 10,
            ..TEST_BUDGET
        };
        let report = drain(
            &db,
            "project",
            &provider,
            &|| 1,
            &owned,
            budget,
            Instant::now,
        )
        .await
        .unwrap();
        assert_eq!(report.stop, stop);
        assert_eq!(
            *asked.lock().unwrap(),
            if stop == ChunkStop::Done { 5 } else { 3 }
        );
        let with_vectors: Vec<usize> = (0..names.len())
            .filter(|at| !row_dump(&db, ids[*at]).is_empty())
            .collect();
        assert_eq!(with_vectors, embedded);
    }
}

#[tokio::test]
async fn chunk_drain_stops_at_first_refusal_and_resumes_after_cursor() {
    let (_dir, db) = database();
    let first = compartment(&db, "first", "Waits until next round.");
    let second = compartment(&db, "second", "The provider rate limits this request.");
    let third = compartment(&db, "third", "Saved before refusal.");
    let owned = || {
        ["first", "second", "third"]
            .map(|s| ("opencode".into(), s.into()))
            .to_vec()
    };
    let mut replies = [Reply::Complete, Reply::RateLimited].into_iter();
    let (provider, inputs) =
        endpoint_replies(move || replies.next().unwrap_or(Reply::Complete)).await;
    let report = drain(
        &db,
        "project",
        &provider,
        &|| 1,
        &owned,
        TEST_BUDGET,
        Instant::now,
    )
    .await
    .unwrap();
    assert_eq!(report.stop, ChunkStop::Refusal);
    assert_eq!(report.summaries, 1);
    assert_eq!(inputs.lock().unwrap().len(), 2);
    assert_eq!(row_dump(&db, third).len(), 1);
    assert!(row_dump(&db, second).is_empty());
    assert!(row_dump(&db, first).is_empty());
    assert_eq!(looked(&db, "project"), [(second, third)]);

    let report = drain(
        &db,
        "project",
        &provider,
        &|| 2,
        &owned,
        TEST_BUDGET,
        Instant::now,
    )
    .await
    .unwrap();
    assert_eq!(report.summaries, 1);
    assert_eq!(
        inputs.lock().unwrap()[2],
        ["History\nWaits until next round."]
    );
    assert_eq!(row_dump(&db, first).len(), 1);
    let report = drain(
        &db,
        "project",
        &provider,
        &|| 3,
        &owned,
        TEST_BUDGET,
        Instant::now,
    )
    .await
    .unwrap();
    assert_eq!(report.summaries, 1);
    assert_eq!(row_dump(&db, second).len(), 1);
}

/// Gives the chat one message long enough for more windows than two requests
/// carry.
fn long_message(db: &ContextDb, session: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
             VALUES (?1,1,'m1','user',?2)",
            [
                session,
                &(0..2000)
                    .map(|index| format!("Detail {index} of the SQLite store. "))
                    .collect::<String>(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid)
             VALUES (?1,1,?2)",
            params![session, conn.last_insert_rowid()],
        )
        .unwrap();
    });
}

/// The provider gives nothing for the second part of a long summary. The part
/// it did give stays, later summaries get their turn, and the next round asks
/// only for what is missing.
#[tokio::test]
async fn a_summary_answered_in_part_keeps_that_part_and_asks_only_for_the_rest() {
    let (_dir, db) = database();
    let short = compartment(&db, "short", "Gets a vector this round.");
    let long = compartment(&db, "long", "The summary of a long raw message.");
    long_message(&db, "long");
    let owned = || {
        ["short", "long"]
            .map(|s| ("opencode".into(), s.into()))
            .to_vec()
    };
    let mut replies = [Reply::Complete, Reply::Empty].into_iter();
    let (provider, inputs) =
        endpoint_replies(move || replies.next().unwrap_or(Reply::Complete)).await;
    let round = |at: i64| {
        let (db, provider, owned) = (&db, &provider, &owned);
        async move {
            drain(
                db,
                "project",
                provider,
                &|| at,
                owned,
                TEST_BUDGET,
                Instant::now,
            )
            .await
            .unwrap()
        }
    };
    let report = round(1).await;
    assert_eq!(report.stop, ChunkStop::Done);
    assert_eq!((report.windows, report.summaries), (VECTOR_BATCH + 1, 1));
    assert_eq!(row_dump(&db, long).len(), VECTOR_BATCH);
    assert_eq!(row_dump(&db, short).len(), 1);
    let first = std::mem::take(&mut *inputs.lock().unwrap());
    assert_eq!(first.len(), 3);
    assert_eq!(first[2], ["History\nGets a vector this round."]);

    let report = round(2).await;
    assert_eq!((report.stop, report.summaries), (ChunkStop::Done, 1));
    let second = inputs.lock().unwrap().concat();
    assert_eq!(row_dump(&db, long).len(), VECTOR_BATCH + second.len());
    assert_eq!(second[..first[1].len()], first[1]);
    assert!(first[0].iter().all(|text| !second.contains(text)));
}

/// The round's time ends inside a long summary. What it got stays, and the
/// next round goes on with that summary before it goes further down.
#[tokio::test]
async fn a_summary_cut_short_by_the_rounds_end_is_the_next_rounds_first() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, db) = database();
    let older = compartment(&db, "older", "Waits its turn.");
    let long = compartment(&db, "long", "The summary of a long raw message.");
    long_message(&db, "long");
    let owned = || {
        ["older", "long"]
            .map(|s| ("opencode".into(), s.into()))
            .to_vec()
    };
    let late = Arc::new(AtomicBool::new(false));
    let after_request = Arc::clone(&late);
    let (provider, inputs) = endpoint(Box::new(move || {
        after_request.store(true, Ordering::SeqCst)
    }))
    .await;
    let start = Instant::now();
    let now = || start + TEST_BUDGET.time * u32::from(late.load(Ordering::SeqCst));
    let report = drain(&db, "project", &provider, &|| 1, &owned, TEST_BUDGET, now)
        .await
        .unwrap();
    assert_eq!(report.stop, ChunkStop::Deadline);
    assert_eq!((report.windows, report.summaries), (VECTOR_BATCH, 0));
    assert!(report.backlog);
    assert_eq!(row_dump(&db, long).len(), VECTOR_BATCH);
    // The stored position is behind it, so after a restart it is not first.
    assert_eq!(looked(&db, "project"), [(long, long)]);

    let report = embed(&db, "project", &provider, &|| 2, &owned)
        .await
        .unwrap();
    assert_eq!((report.stop, report.summaries), (ChunkStop::Done, 2));
    let texts = inputs.lock().unwrap().concat();
    assert_eq!(texts.last().unwrap(), "History\nWaits its turn.");
    let distinct: BTreeSet<_> = texts.iter().collect();
    assert_eq!(distinct.len(), texts.len(), "no window was sent twice");
    assert_eq!(row_dump(&db, older).len(), 1);
}

/// Six chats with one summary each and an endpoint that takes everything.
/// `asked` gives the numbers of the summaries sent since it was last called.
struct SixChats {
    _dir: tempfile::TempDir,
    db: ContextDb,
    provider: Provider,
    inputs: Arc<Mutex<Vec<Vec<String>>>>,
    chats: Mutex<Vec<String>>,
}

impl SixChats {
    async fn new(first: Vec<Reply>) -> Self {
        let (dir, db) = database();
        let mut replies = first.into_iter();
        let (provider, inputs) =
            endpoint_replies(move || replies.next().unwrap_or(Reply::Complete)).await;
        let all = Self {
            _dir: dir,
            db,
            provider,
            inputs,
            chats: Mutex::default(),
        };
        for chat in 1..=6 {
            all.add(chat);
            all.open(chat);
        }
        all
    }

    fn add(&self, chat: i64) {
        assert_eq!(
            compartment(&self.db, &chat.to_string(), &format!("{chat}")),
            chat
        );
    }

    fn open(&self, chat: i64) {
        self.chats.lock().unwrap().push(chat.to_string());
    }

    async fn round(&self, summaries: usize, at: i64) -> (Vec<i64>, DrainReport) {
        self.round_of(&self.provider, summaries, at).await
    }

    async fn round_of(
        &self,
        provider: &Provider,
        summaries: usize,
        at: i64,
    ) -> (Vec<i64>, DrainReport) {
        let owned = || {
            let chats = self.chats.lock().unwrap();
            chats
                .iter()
                .map(|chat| ("opencode".into(), chat.clone()))
                .collect()
        };
        let budget = Budget {
            summaries,
            ..TEST_BUDGET
        };
        let report = drain(
            &self.db,
            "project",
            provider,
            &|| at,
            &owned,
            budget,
            Instant::now,
        )
        .await
        .unwrap();
        let asked = std::mem::take(&mut *self.inputs.lock().unwrap())
            .concat()
            .iter()
            .map(|text| text.strip_prefix("History\n").unwrap().parse().unwrap())
            .collect();
        (asked, report)
    }
}

/// New summaries first, the newest of them first, then on down from where the
/// last round stopped, over restarts too.
#[tokio::test]
async fn the_newest_summaries_come_first_and_then_the_way_down() {
    let all = SixChats::new(Vec::new()).await;
    assert_eq!(all.round(2, 1).await.0, [6, 5]);
    for chat in [7, 8, 9] {
        all.add(chat);
        all.open(chat);
    }
    // This round can't finish the new ones; the next one closes the gap
    // before it goes further down.
    assert_eq!(all.round(2, 2).await.0, [9, 8]);
    assert_eq!(looked(&all.db, "project"), [(8, 9), (5, 6)]);
    restart(&all.db, "project", &all.provider);
    assert_eq!(all.round(2, 3).await.0, [7, 4]);
    assert_eq!(looked(&all.db, "project"), [(4, 9)]);
    restart(&all.db, "project", &all.provider);
    let (asked, report) = all.round(9, 4).await;
    assert_eq!((asked, report.stop), (vec![3, 2, 1], ChunkStop::Done));
}

/// The summary that ends every round, or the process, is behind the position
/// before it is asked for, so a restart doesn't begin with it.
#[tokio::test]
async fn a_failing_summary_is_not_the_first_one_after_a_restart() {
    let all = SixChats::new(vec![Reply::Complete, Reply::RateLimited]).await;
    let (asked, report) = all.round(9, 1).await;
    assert_eq!((asked, report.stop), (vec![6, 5], ChunkStop::Refusal));
    restart(&all.db, "project", &all.provider);
    assert_eq!(all.round(2, 2).await.0, [4, 3]);
    assert_eq!(all.round(9, 3).await.0, [2, 1]);
    // It gets its vector in the lap that every restart leads to.
    assert_eq!(all.round(9, 4).await.0, [5]);
}

/// The process ends while the provider is being asked. The position was stored
/// before the request, so the next process doesn't begin with the summary that
/// may have ended the last one.
#[tokio::test]
async fn a_process_that_dies_during_a_request_leaves_that_summary_behind_it() {
    let all = SixChats::new(Vec::new()).await;
    let asked = async {
        while all.inputs.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        biased;
        () = asked => {}
        _ = all.round(9, 1) => panic!("the round must end during its first request"),
    }
    let first = std::mem::take(&mut *all.inputs.lock().unwrap()).concat();
    assert_eq!(first, ["History\n6"]);
    assert!(row_dump(&all.db, 6).is_empty(), "the answer came too late");
    assert_eq!(looked(&all.db, "project"), [(6, 6)]);
    restart(&all.db, "project", &all.provider);
    assert_eq!(all.round(2, 2).await.0, [5, 4]);
}

/// The round's time runs out on a summary the provider gives nothing for.
/// Going on with it would begin every round the same way, so the next round
/// begins below it. It is tried again once the lap is over.
#[tokio::test]
async fn a_summary_that_gets_nowhere_until_the_rounds_end_isnt_first_again() {
    let all = SixChats::new(vec![Reply::Empty]).await;
    let owned = || {
        (1..=6)
            .map(|chat| ("opencode".into(), chat.to_string()))
            .collect()
    };
    // The one request takes all of the round's time.
    let start = Instant::now();
    let now = || start + TEST_BUDGET.time * u32::from(!all.inputs.lock().unwrap().is_empty());
    let report = drain(
        &all.db,
        "project",
        &all.provider,
        &|| 1,
        &owned,
        TEST_BUDGET,
        now,
    )
    .await
    .unwrap();
    assert_eq!((report.stop, report.windows), (ChunkStop::Deadline, 0));
    let first = std::mem::take(&mut *all.inputs.lock().unwrap()).concat();
    assert_eq!(first, ["History\n6"]);
    assert_eq!(all.round(2, 2).await.0, [5, 4]);
    assert_eq!(all.round(9, 3).await.0, [3, 2, 1]);
    assert_eq!(all.round(9, 4).await.0, [6]);
}

/// A model without any vectors starts with the newest summary, wherever the
/// lap for the last model stood.
#[tokio::test]
async fn another_model_starts_with_the_newest_summaries() {
    let all = SixChats::new(Vec::new()).await;
    assert_eq!(all.round(3, 1).await.0, [6, 5, 4]);
    let (other, inputs) = endpoint(Box::new(|| {})).await;
    all.round_of(&other, 2, 2).await;
    assert_eq!(
        inputs.lock().unwrap().concat(),
        ["History\n6", "History\n5"]
    );
}

/// A position from before 1.0.0-beta.1 says that everything up to a number was looked
/// at. Believing it would leave out the old chats, or the new ones. The lap it
/// leads to instead asks for nothing that has its vector.
#[tokio::test]
async fn an_older_versions_position_neither_hides_nor_repeats_a_history() {
    for number in ["3", "6"] {
        let all = SixChats::new(Vec::new()).await;
        assert_eq!(all.round(2, 1).await.0, [6, 5]);
        restart(&all.db, "project", &all.provider);
        let value = |key: &str| -> Option<String> {
            all.db.with_connection(|conn| {
                conn.query_row(
                    "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .optional()
                .unwrap()
            })
        };
        all.db.with_connection(|conn| {
            conn.execute(
                "DELETE FROM schema_migrations_meta WHERE key LIKE 'ck_mc_chunk%'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO schema_migrations_meta VALUES ('ck_mc_chunk_cursor:project', ?1)",
                [number],
            )
            .unwrap();
        });
        let (asked, report) = all.round(9, 2).await;
        assert_eq!((asked, report.stop), (vec![4, 3, 2, 1], ChunkStop::Done));
        assert_eq!(value("ck_mc_chunk_cursor:project"), None);
        assert!(value("ck_mc_chunk_cursor:newest:project").is_some());
    }
}

/// A chat opened while a lap goes on has its summaries looked at in their
/// place, also those the lap is already past.
#[tokio::test]
async fn a_chat_opened_during_a_lap_doesnt_wait_for_the_next_one() {
    let all = SixChats::new(Vec::new()).await;
    all.chats.lock().unwrap().retain(|chat| chat != "5");
    assert_eq!(all.round(3, 1).await.0, [6, 4, 3]);
    all.open(5);
    let (asked, report) = all.round(1, 2).await;
    assert_eq!(asked, [5]);
    assert!(report.backlog, "the way down goes on after a short pause");
    assert_eq!(all.round(9, 3).await.0, [2, 1]);
    assert_eq!(all.round(9, 4).await.0, [0; 0]);
}

/// Memory of the rounds and the stored position end at the same place as one
/// look at everything: whatever arrives in between, every summary gets its
/// vector, and none is asked for twice.
#[tokio::test]
async fn rounds_restarts_and_new_summaries_leave_nothing_out() {
    let mut next = random(0x9e37_79b9_7f4a_7c15);
    let all = SixChats::new(Vec::new()).await;
    let mut asked = Vec::new();
    let mut newest = 6;
    for at in 1..60 {
        for _ in 0..next(3) {
            newest += 1;
            all.add(newest);
            all.open(newest);
        }
        if next(3) == 0 {
            restart(&all.db, "project", &all.provider);
        }
        asked.extend(all.round(1 + next(3) as usize, at).await.0);
    }
    for at in 60..63 {
        asked.extend(all.round(200, at).await.0);
    }
    asked.sort_unstable();
    assert_eq!(asked, (1..=newest).collect::<Vec<_>>());
}

#[tokio::test]
async fn upkeep_chunk_rows_match_search_and_leave_standalone_sessions_untouched() {
    let (_dir, db) = database();
    let own = compartment(&db, "managed", "Fallback body.");
    let plugin = compartment(
        &db,
        "standalone",
        "Plugin summary changed after its vector.",
    );
    let other_project = compartment(&db, "other-project", "Not this project's history.");
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let model = provider.chunk_model_id();
    db.with_connection(|conn| conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, project_path, harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
         VALUES (?1, 'standalone', 'project', 'opencode', 0, 1, 3, 'plugin-hash', ?2, 2, ?3, 7)", params![plugin, model, encode(&[0., 1.])],
    ).unwrap());
    let before = row_dump(&db, plugin);
    let owned = || vec![("opencode".into(), "managed".into())];
    assert_eq!(upkeep(&db, None, &owned).await, Report::default());
    assert!(row_dump(&db, own).is_empty());
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        1
    );
    assert_eq!(before, row_dump(&db, plugin));
    assert!(row_dump(&db, other_project).is_empty());
    assert_eq!(
        *inputs.lock().unwrap(),
        vec![vec!["History\nFallback body.".to_string()]]
    );
    db.with_connection(|conn| {
        let fields: (String, String, String, i64, i64, i64, String, i64, Vec<u8>, i64) = conn.query_row(
            "SELECT session_id, project_path, harness, window_index, start_ordinal, end_ordinal, model_id, dims, vector, created_at FROM compartment_chunk_embeddings WHERE compartment_id = ?1",
            [own], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)),
        ).unwrap();
        assert_eq!((&fields.0, &fields.1, &fields.2), (&"managed".to_string(), &"project".to_string(), &"opencode".to_string()));
        assert_eq!((fields.3, fields.4, fields.5), (SUMMARY_WINDOW as i64, 1, 3));
        assert_eq!(fields.6, model);
        assert_eq!(fields.7, 2);
        assert_eq!(fields.9, 1234);
        let vector = crate::embedding::decode(&fields.8).unwrap();
        assert_eq!(vector, vec![3.0, 4.0]);
        let hits = crate::search::sources::search_chunks(conn, "managed", Some(&crate::storage_name::StorageId::own("managed")), "project", 10, 3, None, crate::search::sources::Semantic { vector: &vector, model_id: &provider.model_id(), chunk_model_id: &model });
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].compartment_id, own);
    });
    assert_eq!(upkeep(&db, Some(provider), &owned).await.chunks_embedded, 0);
    assert_eq!(inputs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn upkeep_changed_summary_replaces_windows_and_deletes_surplus() {
    let (_dir, db) = database();
    let own = compartment(
        &db,
        "managed",
        &"Detailed history of the SQLite store. ".repeat(2000),
    );
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let owned = || vec![("opencode".into(), "managed".into())];
    db.with_connection(|conn| conn.execute(
        "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<20)
         INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, project_path, harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
         SELECT ?1, 'managed', 'project', 'opencode', i, 1, 3, 'old fallback', ?2, 2, ?3, 0 FROM n",
        params![own, provider.chunk_model_id(), encode(&[1., 0.])],
    ).unwrap());
    let first = upkeep(&db, Some(provider.clone()), &owned)
        .await
        .chunks_embedded;
    assert_eq!(first, 1);
    assert_eq!(inputs.lock().unwrap()[0].len(), 1);
    assert_eq!(row_dump(&db, own).len(), 1);
    let old = row_dump(&db, own);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET title = 'Updated', p1 = 'Replacement.' WHERE id = ?1",
            [own],
        )
        .unwrap()
    });
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        1
    );
    assert_eq!(row_dump(&db, own).len(), 1);
    assert_ne!(old[0], row_dump(&db, own)[0]);
    assert_eq!(
        inputs.lock().unwrap().last().unwrap(),
        &["Updated\nReplacement.".to_string()]
    );
    assert_eq!(upkeep(&db, Some(provider), &owned).await.chunks_embedded, 0);
}

#[tokio::test]
async fn upkeep_does_not_save_a_summary_edited_during_http() {
    let (_dir, db) = database();
    let own = compartment(&db, "managed", "Original.");
    let path = db.path.clone();
    let mut requests = 0;
    let (provider, _) = endpoint(Box::new(move || {
        requests += 1;
        // A second connection can take the write lock while the request is in flight.
        let conn =
            crate::context_db::open_connection(&path, rusqlite::OpenFlags::default()).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        if requests == 2 {
            tx.execute(
                "UPDATE compartments SET p1 = 'Edited during request.' WHERE id = ?1",
                [own],
            )
            .unwrap();
        } else {
            tx.execute(
                "UPDATE compartments SET importance = importance WHERE id = ?1",
                [own],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }))
    .await;
    let owned = || vec![("opencode".into(), "managed".into())];
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        1
    );
    let original = row_dump(&db, own);
    db.with_connection(|c| {
        c.execute(
            "UPDATE compartments SET p1 = 'Before request.' WHERE id = ?1",
            [own],
        )
        .unwrap()
    });
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        0
    );
    assert_eq!(row_dump(&db, own), original);
    assert_eq!(upkeep(&db, Some(provider), &owned).await.chunks_embedded, 1);
    assert_ne!(row_dump(&db, own), original);
}

#[tokio::test]
async fn upkeep_revalidates_managed_session_scope_after_http() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, db) = database();
    let own = compartment(&db, "managed", "Original.");
    let active = Arc::new(AtomicBool::new(true));
    let live = active.clone();
    let mut requests = 0;
    let (provider, _) = endpoint(Box::new(move || {
        requests += 1;
        if requests == 2 {
            live.store(false, Ordering::SeqCst);
        }
    }))
    .await;
    let owned = || {
        if active.load(Ordering::SeqCst) {
            vec![("opencode".into(), "managed".into())]
        } else {
            Vec::new()
        }
    };
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        1
    );
    let original = row_dump(&db, own);
    db.with_connection(|c| {
        c.execute(
            "UPDATE compartments SET p1 = 'Moved project.' WHERE id = ?1",
            [own],
        )
        .unwrap()
    });
    assert_eq!(upkeep(&db, Some(provider), &owned).await.chunks_embedded, 0);
    assert_eq!(row_dump(&db, own), original);
}

#[tokio::test]
async fn upkeep_adds_and_replaces_the_summary_window_without_reembedding_current_raw() {
    let (_dir, db) = database();
    let own = compartment(&db, "managed", "First summary paraphrase.");
    db.with_connection(|conn| {
        conn.execute("UPDATE message_fts_rowid_map_backfill_state SET completed = 0", []).unwrap();
        for (ordinal, role, text) in [(1, "user", "  Find\n the history. "), (2, "user", "Group adjacent roles."), (3, "assistant", "Read the raw chunks.")] {
            conn.execute("INSERT INTO message_history_fts(session_id, message_ordinal, message_id, role, content) VALUES ('managed', ?1, ?2, ?3, ?4)", params![ordinal, ordinal.to_string(), role, text]).unwrap();
            let rowid = conn.last_insert_rowid();
            conn.execute("INSERT INTO message_fts_rowid_map(session_id, message_ordinal, fts_rowid) VALUES ('managed', ?1, ?2)", params![ordinal, rowid]).unwrap();
            conn.execute("INSERT INTO message_history_source(session_id, message_id, message_ordinal, source_version, normalized_content_hash, role, harness, updated_at) VALUES ('managed', ?1, ?2, 'v1', 'not-empty', ?3, 'opencode', 1)", params![ordinal.to_string(), ordinal, role]).unwrap();
        }
    });
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let raw = "[1-2] U: Find the history. / Group adjacent roles.\n[3] A: Read the raw chunks.";
    // A row at the raw slot as an older build would have left it.
    db.with_connection(|conn| conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, project_path, harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
         VALUES (?1, 'managed', 'project', 'opencode', 0, 1, 3, ?2, ?3, 2, ?4, 17)",
        params![own, format!("{:x}", Sha256::digest(raw.as_bytes())), provider.chunk_model_id(), encode(&[1., 0.])],
    ).unwrap());
    let raw_before = row_dump(&db, own)[0].clone();
    let owned = || vec![("opencode".into(), "managed".into())];
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        1
    );
    assert_eq!(
        inputs.lock().unwrap()[0],
        vec!["History\nFirst summary paraphrase."]
    );
    assert_eq!(row_dump(&db, own).len(), 2);
    assert_eq!(row_dump(&db, own)[0], raw_before);
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE compartments SET p1='Second summary paraphrase.' WHERE id=?1",
            [own],
        )
        .unwrap()
    });
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        1
    );
    assert_eq!(
        inputs.lock().unwrap()[1],
        vec!["History\nSecond summary paraphrase."]
    );
    let first = row_dump(&db, own);
    assert_eq!(first[0], raw_before);
    db.with_connection(|conn| {
        conn.execute("UPDATE message_history_fts SET content = 'Changed raw text.' WHERE session_id = 'managed' AND message_ordinal = 3", []).unwrap();
        conn.execute("DELETE FROM message_fts_rowid_map WHERE session_id = 'managed' AND message_ordinal = 3", []).unwrap();
    });
    assert_eq!(
        upkeep(&db, Some(provider.clone()), &owned)
            .await
            .chunks_embedded,
        0
    );
    assert_eq!(row_dump(&db, own), first);
    db.with_connection(|conn| conn.execute("INSERT INTO message_fts_rowid_map(session_id, message_ordinal, fts_rowid) SELECT 'managed', 3, rowid FROM message_history_fts WHERE session_id = 'managed' AND message_ordinal = 3", []).unwrap());
    assert_eq!(upkeep(&db, Some(provider), &owned).await.chunks_embedded, 1);
    assert_ne!(row_dump(&db, own), first);
    assert_eq!(inputs.lock().unwrap()[2].len(), 1);
    assert!(inputs.lock().unwrap()[2][0].ends_with("[3] A: Changed raw text."));
    assert_eq!(row_dump(&db, own)[1], first[1]);
}

/// Before summaries had a slot of their own, a summary whose messages were
/// gone already had the vector of its text, in the first slot. It moves
/// without a new request.
#[tokio::test]
async fn upkeep_moves_the_vector_of_a_summary_without_messages_to_its_own_slot() {
    let (_dir, db) = database();
    let own = compartment(&db, "managed", "Only the summary is left.");
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let text = "History\nOnly the summary is left.";
    db.with_connection(|conn| conn.execute(
        "INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, project_path, harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
         VALUES (?1, 'managed', 'project', 'opencode', 0, 1, 3, ?2, ?3, 2, ?4, 17)",
        params![own, format!("{:x}", Sha256::digest(text.as_bytes())), provider.chunk_model_id(), encode(&[0.6, 0.8])],
    ).unwrap());
    upkeep(&db, Some(provider), &|| {
        vec![("opencode".into(), "managed".into())]
    })
    .await;
    assert!(inputs.lock().unwrap().is_empty());
    let rows: Vec<(i64, Vec<u8>)> = db.with_connection(|conn| {
        conn.prepare("SELECT window_index, vector FROM compartment_chunk_embeddings WHERE compartment_id = ?1")
            .unwrap()
            .query_map([own], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    });
    assert_eq!(rows, [(SUMMARY_WINDOW as i64, encode(&[0.6, 0.8]))]);
}

/// Write one message as the indexer does: whatever stood at that number goes
/// first, so the newest message keeps its full-text row id when it changes.
fn message(db: &ContextDb, session: &str, ordinal: i64, text: &str) {
    db.with_connection(|conn| {
        for sql in [
            "DELETE FROM message_history_fts WHERE rowid = (SELECT fts_rowid
               FROM message_fts_rowid_map WHERE session_id = ?1 AND message_ordinal = ?2)",
            "DELETE FROM message_fts_rowid_map WHERE session_id = ?1 AND message_ordinal = ?2",
            "DELETE FROM message_history_source WHERE session_id = ?1 AND message_ordinal = ?2",
        ] {
            conn.execute(sql, params![session, ordinal]).unwrap();
        }
        let (id, role) = (
            format!("m{ordinal}"),
            ["assistant", "user"][(ordinal % 2) as usize],
        );
        conn.execute(
            "INSERT INTO message_history_fts(session_id, message_ordinal, message_id, role, content)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session, ordinal, id, role, text],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id, message_ordinal, fts_rowid)
             VALUES (?1, ?2, ?3)",
            params![session, ordinal, conn.last_insert_rowid()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_history_source(session_id, message_id, message_ordinal,
                source_version, normalized_content_hash, role, harness, updated_at)
             VALUES (?1, ?2, ?3, 'v', ?4, ?5, 'opencode', 1)",
            params![
                session,
                id,
                ordinal,
                crate::search::messages::content_hash(text),
                role
            ],
        )
        .unwrap();
    });
}

/// The chat's summary number `sequence`, over ten messages of its own.
fn summary_of_ten(db: &ContextDb, session: &str, sequence: i64, title: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO compartments(session_id, harness, sequence, start_message, end_message, title, p1, content, created_at)
             VALUES (?1, 'opencode', ?2, ?2 * 10 + 1, ?2 * 10 + 10, ?3, 'Short', 'Long', 1)",
            params![session, sequence, title],
        )
        .unwrap()
    });
}

fn all_rows(db: &ContextDb) -> Vec<String> {
    db.with_connection(|conn| {
        conn.prepare(
            "SELECT json_array(id, compartment_id, session_id, project_path, window_index,
                    start_ordinal, end_ordinal, chunk_hash, hex(vector), created_at)
             FROM compartment_chunk_embeddings ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    })
}

fn random(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut state = seed;
    move |below| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    }
}

/// Two stores go through the same changes and rounds, and one of them forgets
/// between rounds what it found up to date, so it reads every message again,
/// as every round once did. Both ask for the same texts, save the same rows,
/// report the same and stop at the same place. The rounds lie so far apart
/// that each may look at every summary.
#[tokio::test]
async fn remembering_what_is_up_to_date_changes_no_round() {
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let model = provider.chunk_model_id();
    let mut next = random(0x2545_f491_4f6c_dd1d);
    let stores = [database(), database()];
    let chats = ["one", "two", "three", "four"];
    let mut summaries = [0_i64; 4];
    let (mut remembered, mut embedded) = (0, 0);
    for round in 0..60 {
        for _ in 0..next(4) {
            let chat = next(4) as usize;
            let (session, count) = (chats[chat], summaries[chat]);
            let ordinal = 1 + next((count.max(1) * 10 + 10) as u64) as i64;
            let text = format!("words of round {round}");
            let sequence = next(count.max(1) as u64) as i64;
            let change = next(8);
            for (_dir, db) in &stores {
                match change {
                    0..=2 => summary_of_ten(db, session, count, &text),
                    3 | 4 => message(db, session, ordinal, &text),
                    5 => db.with_connection(|conn| {
                        conn.execute(
                            "UPDATE compartments SET title = ?3 WHERE session_id = ?1 AND sequence = ?2",
                            params![session, sequence, text],
                        )
                        .unwrap();
                    }),
                    6 => db.with_connection(|conn| {
                        conn.execute(
                            "DELETE FROM compartment_chunk_embeddings WHERE compartment_id =
                               (SELECT id FROM compartments WHERE session_id = ?1 AND sequence = ?2)",
                            params![session, sequence],
                        )
                        .unwrap();
                    }),
                    // The text the indexer has not taken in yet.
                    _ => db.with_connection(|conn| {
                        conn.execute(
                            "DELETE FROM message_fts_rowid_map WHERE session_id = ?1 AND message_ordinal = ?2",
                            params![session, ordinal],
                        )
                        .unwrap();
                    }),
                }
            }
            summaries[chat] += i64::from(change <= 2);
        }
        // Now and then a chat works in another project for a round.
        let away = next(6) as usize;
        let owned = || {
            (0..chats.len())
                .filter(|chat| *chat != away)
                .map(|chat| ("opencode".into(), chats[chat].into()))
                .collect()
        };
        let budget = Budget {
            summaries: 1 + next(4) as usize,
            ..TEST_BUDGET
        };
        let mut outcomes = Vec::new();
        for (index, (_dir, db)) in stores.iter().enumerate() {
            if index == 1 {
                let mut rounds = ROUNDS.get(db, "project", &model).unwrap_or_default();
                rounds.up_to_date.clear();
                ROUNDS.set(db, "project", &model, Some(rounds));
            } else {
                remembered += ROUNDS
                    .get(db, "project", &model)
                    .map_or(0, |rounds| rounds.up_to_date.len());
            }
            let report = drain(
                db,
                "project",
                &provider,
                &|| round * FULL_LAP_MS,
                &owned,
                budget,
                Instant::now,
            )
            .await;
            let report = report.unwrap();
            embedded += report.summaries;
            outcomes.push((
                format!("{report:?}"),
                std::mem::take(&mut *inputs.lock().unwrap()),
                all_rows(db),
                looked(db, "project"),
            ));
        }
        assert_eq!(outcomes[0], outcomes[1], "round {round}");
    }
    assert!(embedded > 60, "{embedded}");
    assert!(remembered > 200, "{remembered}");
}

/// The ids a round visits, against the one query over the whole store that
/// used to list them.
#[test]
fn a_projects_summaries_are_listed_as_the_whole_store_scan_listed_them() {
    let (_dir, db) = database();
    let mut next = random(0x9e37_79b9_7f4a_7c15);
    for sequence in 0..400_i64 {
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO compartments(session_id, harness, sequence, start_message, end_message, title, content, created_at)
                 VALUES (?1, ?2, ?3, 1, 1, '', '', 1)",
                params![
                    format!("chat-{}", next(12)),
                    ["opencode", "pi"][next(2) as usize],
                    sequence
                ],
            )
            .unwrap()
        });
    }
    for _ in 0..50 {
        let scope: Vec<(String, String)> = (0..1 + next(8))
            .map(|_| {
                (
                    ["opencode", "pi"][next(2) as usize].into(),
                    // Some name no chat, and some repeat.
                    format!("chat-{}", next(14)),
                )
            })
            .collect();
        let after = next(420) as i64;
        let before = after + next(420) as i64;
        let scanned: Vec<i64> = db.with_connection(|conn| {
            conn.prepare(
                "SELECT c.id FROM compartments c WHERE c.id > ?1 AND c.id < ?3 AND EXISTS (
                    SELECT 1 FROM json_each(?2) scope WHERE c.harness = json_extract(scope.value, '$[0]')
                    AND c.session_id = json_extract(scope.value, '$[1]')) ORDER BY c.id",
            )
            .unwrap()
            .query_map(
                params![after, serde_json::to_string(&scope).unwrap(), before],
                |row| row.get(0),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        });
        let listed = summaries_between(&db, &scope, (after, before)).unwrap();
        assert_eq!(listed.into_iter().collect::<Vec<_>>(), scanned);
    }
}

/// A lap over a project whose vectors are all up to date reads no message
/// text, writes nothing, and costs the same however many summaries the other
/// projects have.
#[tokio::test]
async fn a_lap_with_nothing_to_do_reads_no_text_and_writes_nothing() {
    use crate::sql_work::SqlWork;
    use std::sync::atomic::{AtomicI64, Ordering};
    let (_dir, db) = database();
    let (chats, each) = (10, 20);
    let session = |chat: i64| format!("chat-{chat}");
    for chat in 0..chats {
        for sequence in 0..each {
            summary_of_ten(&db, &session(chat), sequence, "History");
            for ordinal in sequence * 10 + 1..=sequence * 10 + 10 {
                message(
                    &db,
                    &session(chat),
                    ordinal,
                    &format!("Message {ordinal} of chat {chat}."),
                );
            }
        }
    }
    let (provider, inputs) = endpoint(Box::new(|| {})).await;
    let owned = || {
        (0..chats)
            .map(|chat| ("opencode".into(), session(chat)))
            .collect()
    };
    let time = AtomicI64::new(0);
    let clock = || time.load(Ordering::SeqCst);
    // Each round comes when a lap over everything is due again.
    let round = || {
        time.fetch_add(FULL_LAP_MS, Ordering::SeqCst);
        embed(&db, "project", &provider, &clock, &owned)
    };
    let summaries = (chats * each) as usize;
    assert_eq!(round().await.unwrap().summaries, summaries);
    inputs.lock().unwrap().clear();
    let work = db.with_connection(SqlWork::watch);

    // The first round after the vectors were saved proves each one once.
    assert_eq!(round().await.unwrap().stop, ChunkStop::Done);
    let first = work.take();
    assert_eq!(first.running("JOIN message_history_fts"), summaries);
    assert!(first.running("INSERT INTO schema_migrations_meta") <= summaries / CURSOR_STEP + 1);

    assert_eq!(round().await.unwrap().stop, ChunkStop::Done);
    let idle = work.take();
    assert_eq!(idle.running("message_history_fts"), 0);
    assert_eq!(idle.running("INSERT"), 0);

    for sequence in 0..3_000 {
        summary_of_ten(&db, "elsewhere", sequence, "Another project's");
    }
    work.take();
    assert_eq!(round().await.unwrap().stop, ChunkStop::Done);
    let crowded = work.take();
    assert_eq!(
        (crowded.rows, crowded.statements.len()),
        (idle.rows, idle.statements.len())
    );
    assert!(
        crowded.steps.abs_diff(idle.steps) < 100,
        "{} steps, {} without the other project",
        crowded.steps,
        idle.steps
    );
    assert!(inputs.lock().unwrap().is_empty());

    // One changed message costs its own summary and no other.
    message(&db, &session(3), 45, "A changed message.");
    work.take();
    assert_eq!(round().await.unwrap().summaries, 1);
    assert_eq!(work.take().running("JOIN message_history_fts AS fts"), 3);
}

const STAMP: &str = "LEFT JOIN message_history_source";

/// Between two laps a round reads the messages of new summaries only, and of
/// those an earlier round left without vectors.
#[tokio::test]
async fn between_laps_a_round_looks_only_at_new_and_open_summaries() {
    use crate::sql_work::SqlWork;
    use std::sync::atomic::{AtomicI64, Ordering};
    let (_dir, db) = database();
    let fill = |session: &str, sequences: std::ops::Range<i64>| {
        for sequence in sequences {
            summary_of_ten(&db, session, sequence, "History");
            for ordinal in sequence * 10 + 1..=sequence * 10 + 10 {
                message(&db, session, ordinal, &format!("Message {ordinal}."));
            }
        }
    };
    // Its summaries are the oldest, so the position is past them by the time
    // the chat is opened.
    fill("closed", 0..3);
    fill("chat", 0..30);
    // The endpoint gives nothing for the second summary it is asked for.
    let mut asked = 0;
    let (provider, inputs) = endpoint_replies(move || {
        asked += 1;
        if asked == 2 {
            Reply::Empty
        } else {
            Reply::Complete
        }
    })
    .await;
    let time = AtomicI64::new(1);
    let clock = || time.load(Ordering::SeqCst);
    let chats = Mutex::new(vec!["chat"]);
    let owned = || {
        let chats = chats.lock().unwrap();
        chats
            .iter()
            .map(|chat| ("opencode".into(), (*chat).into()))
            .collect()
    };
    let round = |provider: &Provider| {
        let provider = provider.clone();
        let (db, clock, owned) = (&db, &clock, &owned);
        async move { embed(db, "project", &provider, clock, owned).await.unwrap() }
    };
    assert_eq!(round(&provider).await.summaries, 29);
    let work = db.with_connection(SqlWork::watch);
    let asked = || std::mem::take(&mut *inputs.lock().unwrap()).len();
    asked();

    // The one that got no vector is tried again, then nothing is left.
    assert_eq!(round(&provider).await.summaries, 1);
    assert_eq!((asked(), work.take().running(STAMP)), (1, 1));
    let report = round(&provider).await;
    assert_eq!((report.summaries, report.stop), (0, ChunkStop::Done));
    let idle = work.take();
    assert_eq!((asked(), idle.running(STAMP)), (0, 0));
    assert_eq!(idle.running("INSERT"), 0);

    // New summaries, and those of a chat opened since.
    fill("chat", 30..32);
    chats.lock().unwrap().push("closed");
    work.take();
    assert_eq!(round(&provider).await.summaries, 5);
    assert_eq!((asked(), work.take().running(STAMP)), (5, 5));
    round(&provider).await;
    assert_eq!(work.take().running(STAMP), 0);

    // An old summary whose message changed waits for the next lap.
    message(&db, "chat", 45, "A changed message.");
    work.take();
    assert_eq!(round(&provider).await.summaries, 0);
    assert_eq!(work.take().running(STAMP), 0);
    time.fetch_add(FULL_LAP_MS, Ordering::SeqCst);
    assert_eq!(round(&provider).await.summaries, 1);
    assert_eq!(work.take().running(STAMP), 35);

    // Another model has no vectors yet and starts at once.
    let (other, _) = endpoint(Box::new(|| {})).await;
    assert_eq!(round(&other).await.summaries, 35);
}

/// Summaries the endpoint keeps refusing must not use up every round, or the
/// open ones behind them would never be tried.
#[tokio::test]
async fn open_summaries_take_turns_when_the_endpoint_ends_a_round_early() {
    let (_dir, db) = database();
    let names = ["a", "b", "c", "d", "e", "f"];
    for name in names {
        compartment(&db, name, &format!("Summary {name}."));
    }
    let owned = || names.map(|name| ("opencode".into(), name.into())).to_vec();
    // One lap without any vector, then an endpoint that takes nothing. Three
    // refusals in a row would end the lap, and three empty answers would stop
    // all requests for a while.
    let mut asked = 0;
    let (provider, inputs) = endpoint_replies(move || {
        asked += 1;
        if asked == 1 || asked == 4 {
            Reply::Empty
        } else {
            Reply::TooLong
        }
    })
    .await;
    let clock = || 1;
    let round = || embed(&db, "project", &provider, &clock, &owned);
    assert_eq!(round().await.unwrap().stop, ChunkStop::Done);
    inputs.lock().unwrap().clear();
    for _ in 0..2 {
        assert_eq!(round().await.unwrap().stop, ChunkStop::Refusal);
    }
    let tried: Vec<String> = inputs.lock().unwrap().concat();
    let expected: Vec<String> = names
        .iter()
        .rev()
        .map(|name| format!("History\nSummary {name}."))
        .collect();
    assert_eq!(tried, expected);
}

/// The endpoint always refuses the last summaries of a lap, and the last of
/// them ends the round. The lap over all summaries has ended with it, so the next rounds
/// look only at the refused ones.
#[tokio::test]
async fn a_lap_whose_last_summaries_are_refused_does_not_start_over() {
    use crate::sql_work::SqlWork;
    let (_dir, db) = database();
    let names = ["a", "b", "c", "d", "e", "f"];
    for name in names {
        compartment(&db, name, &format!("Summary {name}."));
    }
    let owned = || names.map(|name| ("opencode".into(), name.into())).to_vec();
    let mut asked = 0;
    let (provider, _) = endpoint_replies(move || {
        asked += 1;
        if asked <= names.len() - REFUSED_IN_A_ROW {
            Reply::Complete
        } else {
            Reply::TooLong
        }
    })
    .await;
    let clock = || 1;
    let round = || embed(&db, "project", &provider, &clock, &owned);
    let first = round().await.unwrap();
    assert_eq!((first.summaries, first.stop), (3, ChunkStop::Refusal));
    let work = db.with_connection(SqlWork::watch);
    for _ in 0..2 {
        assert_eq!(round().await.unwrap().stop, ChunkStop::Refusal);
        assert_eq!(work.take().running(STAMP), REFUSED_IN_A_ROW);
    }
}
