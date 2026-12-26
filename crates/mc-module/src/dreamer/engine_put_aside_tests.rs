//! A batch that fails for a reason of its own doesn't keep the run's other
//! batches from being sent, whichever nightly task it belongs to.

use cortexkit_role_llm_runner::run::{RunError, RunResult};

use super::*;
use crate::dreamer::tasks::{classify::Classify, compress_cues::CompressCues, curate::Curate};

/// The provider refuses the content of this one request.
fn refused() -> Ends {
    Ends::Result(Box::new(RunResult::new("run", states::ERROR).with_error(
        RunError::new(
            "permanent",
            "the request was refused",
            "content_policy_violation",
        ),
    )))
}

fn leaked(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// Live memories of the test project, all in one category unless named.
fn insert(db: &ContextDb, rows: &[(i64, &str, &str, String)]) {
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for (id, category, tag, content) in rows {
            tx.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
                                      normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, 'project', ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0)",
                params![
                    id,
                    PROJECT,
                    category,
                    tag,
                    content,
                    crate::memory_writes::normalized_hash(content)
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    });
}

fn architecture(
    ids: std::ops::RangeInclusive<i64>,
) -> Vec<(i64, &'static str, &'static str, String)> {
    ids.map(|id| {
        (
            id,
            "swe:architecture",
            "ARCHITECTURE",
            format!("Fact {id}."),
        )
    })
    .collect()
}

fn engine_of(db: &ContextDb, task: Box<dyn Task>, settings: &Settings) -> Arc<Engine> {
    let engine = Arc::new(
        Engine::new("this", vec![task])
            .with_leases(crate::dreamer::lease_double::SampleLeases::granting())
            .with_mural_enabled(Arc::new(|_, _| true)),
    );
    engine.see_project(db, PROJECT, FOLDER, profile(), settings, 1);
    engine
}

/// One night: the schedule comes due, the runner ends the sends as `ends`
/// says, and every message sent is returned.
async fn night(
    engine: &Arc<Engine>,
    db: &Arc<ContextDb>,
    settings: &Settings,
    ends: &[Ends],
) -> Vec<String> {
    make_due(db);
    let client = Arc::new(Client::new(&["p/a"], ends));
    DispatchFence::tick(engine, db, &client, settings, now_ms())
        .settled(engine)
        .await;
    let sends = client.sends.lock().unwrap();
    sends
        .iter()
        .map(|(_, request)| request.prompt.clone().unwrap())
        .collect()
}

fn outcomes(db: &ContextDb) -> Vec<String> {
    runs(db).into_iter().map(|run| run.1.unwrap()).collect()
}

fn count(db: &ContextDb, sql: &str) -> i64 {
    db.with_connection(|conn| conn.query_row(sql, [], |row| row.get(0)))
        .unwrap()
}

fn classified(ids: std::ops::RangeInclusive<i64>) -> Ends {
    let entries: String = ids
        .map(|id| format!("<memory id=\"{id}\" importance=\"60\"/>"))
        .collect();
    Ends::Reply(leaked(format!("<classify>{entries}</classify>")))
}

#[tokio::test]
async fn classify_goes_on_after_a_refused_or_unreadable_batch_and_sends_it_last_next_time() {
    for failure in [refused(), Ends::Reply("I can't classify these.")] {
        let (_dir, db) = store();
        insert(&db, &architecture(1..=120));
        let settings = Settings::default();
        let engine = engine_of(&db, Box::new(Classify), &settings);
        let sent = night(
            &engine,
            &db,
            &settings,
            &[failure.clone(), classified(101..=120)],
        )
        .await;
        assert_eq!(sent.len(), 2);
        assert!(sent[1].contains("[101] ARCHITECTURE"));
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM memories WHERE classified_at IS NOT NULL"
            ),
            20
        );
        assert_eq!(outcomes(&db), ["applied"]);

        insert(&db, &architecture(121..=130));
        let sent = night(
            &engine,
            &db,
            &settings,
            &[classified(121..=130), failure.clone()],
        )
        .await;
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("[121] ARCHITECTURE"));
        assert!(sent[1].contains("[1] ARCHITECTURE"));

        // Nothing but the batch that fails is left: the run says so.
        night(&engine, &db, &settings, &[failure]).await;
        assert_eq!(outcomes(&db), ["applied", "applied", "failed"]);
    }
}

#[tokio::test]
async fn a_batch_that_fits_no_model_is_put_aside_unsent() {
    let (_dir, db) = store();
    let mut rows = architecture(1..=101);
    rows[0].3 = "word ".repeat(120_000);
    insert(&db, &rows);
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(Classify), &settings);
    make_due(&db);
    let mut client = Client::new(&["p/a"], &[classified(101..=101)]);
    client.route_windows = [("p/a", 100_000)].into();
    let client = Arc::new(client);
    DispatchFence::tick(&engine, &db, &client, &settings, now_ms())
        .settled(&engine)
        .await;
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(
        count(
            &db,
            "SELECT id FROM memories WHERE classified_at IS NOT NULL"
        ),
        101
    );
}

/// A failure that says nothing about the batch it met ends the run, so the
/// other batches don't pay for the same failure.
#[tokio::test]
async fn a_failure_every_batch_would_meet_still_ends_the_run() {
    let (_dir, db) = store();
    insert(&db, &architecture(1..=120));
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(Classify), &settings);
    let sent = night(
        &engine,
        &db,
        &settings,
        &[Ends::Error("the connection was reset")],
    )
    .await;
    assert_eq!(sent.len(), 1);
    assert_eq!(outcomes(&db), ["failed"]);
}

#[tokio::test]
async fn compress_cues_goes_on_after_a_refused_batch() {
    let (_dir, db) = store();
    insert(&db, &architecture(1..=41));
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(CompressCues), &settings);
    let sent = night(
        &engine,
        &db,
        &settings,
        &[
            refused(),
            Ends::Reply("<cues><cue id=\"41\">fact 41</cue></cues>"),
        ],
    )
    .await;
    assert_eq!(sent.len(), 2);
    assert_eq!(
        count(&db, "SELECT id FROM memories WHERE mural_cue IS NOT NULL"),
        41
    );
    assert_eq!(outcomes(&db), ["applied"]);
}

/// The one memory left may never get an answer. Its batch then has nothing
/// that can be used, and it is given up all the same.
#[tokio::test]
async fn compress_cues_stops_paying_for_a_memory_no_reply_answers() {
    for unanswered in ["<cues></cues>", "I won't write about this."] {
        let (_dir, db) = store();
        insert(&db, &architecture(1..=1));
        let settings = Settings::default();
        let engine = engine_of(&db, Box::new(CompressCues), &settings);
        for tries in 1..=3 {
            let sent = night(&engine, &db, &settings, &[Ends::Reply(unanswered)]).await;
            assert_eq!(sent.len(), 1, "night {tries}");
        }
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM memories WHERE mural_cue = 'Fact 1.'"
            ),
            1
        );
        assert!(night(&engine, &db, &settings, &[]).await.is_empty());
    }
}

/// A memory that three runs got no answer for waits a week for the next try.
#[tokio::test]
async fn classify_waits_before_it_asks_again_about_a_memory_no_reply_answers() {
    let (_dir, db) = store();
    insert(&db, &architecture(1..=10));
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(Classify), &settings);
    // The first reply leaves memory 1 out; the later ones have nothing else.
    let sent = night(&engine, &db, &settings, &[classified(2..=10)]).await;
    assert_eq!(sent.len(), 1);
    for _ in 0..2 {
        let sent = night(
            &engine,
            &db,
            &settings,
            &[Ends::Reply("<classify></classify>")],
        )
        .await;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("[1] ARCHITECTURE"));
    }
    // A search that finds the memory changes nothing about that.
    db.with_connection(|conn| crate::search::sources::count_retrievals(conn, &[1]))
        .unwrap();
    assert!(night(&engine, &db, &settings, &[]).await.is_empty());
    assert_eq!(outcomes(&db)[3], "nothing_to_do");

    // Other memories are classified meanwhile.
    insert(&db, &architecture(11..=11));
    let sent = night(&engine, &db, &settings, &[classified(11..=11)]).await;
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].contains("[1] ARCHITECTURE"));

    // A week later it is asked about once more.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE dream_task_runs SET started_at = started_at - ?1, ended_at = ended_at - ?1",
            [7 * 24 * 3_600_000_i64],
        )
    })
    .unwrap();
    let sent = night(&engine, &db, &settings, &[classified(1..=1)]).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("[1] ARCHITECTURE"));
    assert!(night(&engine, &db, &settings, &[]).await.is_empty());
}

/// The runs before a change of its text asked about something else, so the
/// memory is asked about again at once.
#[tokio::test]
async fn classify_asks_again_about_a_memory_whose_text_changed() {
    let (_dir, db) = store();
    insert(&db, &architecture(1..=2));
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(Classify), &settings);
    let nothing = || [Ends::Reply("<classify></classify>")];
    night(&engine, &db, &settings, &[classified(2..=2)]).await;
    for _ in 0..2 {
        night(&engine, &db, &settings, &nothing()).await;
    }
    assert!(night(&engine, &db, &settings, &[]).await.is_empty());
    let edited = "Fact 1, corrected.";
    db.with_connection(|conn| {
        let at = now_ms() + 1;
        conn.execute(
            "UPDATE memories SET content = ?1, normalized_hash = ?2, updated_at = ?3 WHERE id = 1",
            params![edited, crate::memory_writes::normalized_hash(edited), at],
        )?;
        conn.execute(
            "INSERT INTO memory_history(memory_id, revision, previous_text, after_text, applied_at,
                                        reason, evidence_json, source_ids_json, decision_key)
             VALUES (1, 1, 'Fact 1.', ?1, ?2, 'edited', '[]', '[]', 'edit-1')",
            params![edited, at],
        )
    })
    .unwrap();
    let sent = night(&engine, &db, &settings, &nothing()).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("[1] ARCHITECTURE"));
}

/// Sixty-one rules in two parts of one category, and a name in a later one.
fn three_parts(db: &ContextDb) {
    let mut rows: Vec<_> = (1..=61)
        .map(|id| {
            (
                id,
                "swe:project-rules",
                "PROJECT_RULES",
                format!("Rule {id}."),
            )
        })
        .collect();
    rows.push((62, "swe:naming", "NAMING", "Rule 62.".into()));
    insert(db, &rows);
}

fn watermark(db: &ContextDb) -> Option<Value> {
    db.with_connection(|conn| {
        conn.query_row("SELECT watermark_json FROM dream_schedules", [], |row| {
            row.get::<_, Option<String>>(0)
        })
    })
    .unwrap()
    .map(|text| serde_json::from_str(&text).unwrap())
}

const NO_CHANGE: Ends = Ends::Reply("<curate></curate>");

#[tokio::test]
async fn curate_comes_back_once_to_a_part_it_put_aside() {
    let (_dir, db) = store();
    three_parts(&db);
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(Curate), &settings);
    let sent = night(
        &engine,
        &db,
        &settings,
        &[
            refused(),
            NO_CHANGE,
            NO_CHANGE,
            Ends::Reply(
                "<curate><archive id=\"1\" reason=\"one-off\" why=\"a room id\"/></curate>",
            ),
        ],
    )
    .await;
    assert_eq!(sent.len(), 4);
    assert!(sent[1].contains("part=\"2 of 2\""));
    assert!(sent[2].starts_with("## Curate the `NAMING` memories"));
    assert_eq!(sent[3], sent[0]);
    assert_eq!(
        count(&db, "SELECT id FROM memories WHERE status = 'archived'"),
        1
    );
    assert_eq!(outcomes(&db), ["applied"]);
    // The second try left the resume point where the last part put it.
    assert_eq!(watermark(&db), None);

    // Refused both times, it is not sent a third time in the same run. The
    // sixty rules left are one part now.
    let sent = night(&engine, &db, &settings, &[refused(), NO_CHANGE, refused()]).await;
    assert_eq!(sent.len(), 3);
    assert_eq!(outcomes(&db)[1], "nothing_to_do");
}

/// Curate, whose first write panics while `.0` is set.
struct StumblingCurate(Arc<std::sync::atomic::AtomicBool>);

struct StumblingPart(Box<dyn Batch>, Arc<std::sync::atomic::AtomicBool>);

impl Task for StumblingCurate {
    fn kind(&self) -> &'static str {
        Curate.kind()
    }
    fn batches(&self, context: &TaskContext<'_>) -> Result<Vec<Box<dyn Batch>>, String> {
        Ok(Curate
            .batches(context)?
            .into_iter()
            .map(|part| Box::new(StumblingPart(part, Arc::clone(&self.0))) as Box<dyn Batch>)
            .collect())
    }
}

impl run::TaskInput for StumblingPart {
    fn system(&self) -> &str {
        self.0.system()
    }
    fn prompt(&self, window: Window, output: u64) -> Option<String> {
        self.0.prompt(window, output)
    }
    fn accepts(&self, reply: &str) -> Result<(), String> {
        self.0.accepts(reply)
    }
}

impl Batch for StumblingPart {
    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &run::TaskReply,
        run: i64,
    ) -> Result<Applied, String> {
        let stumbles = self.1.swap(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!stumbles, "the first write");
        self.0.apply(tx, reply, run)
    }
    fn apply_again(
        &self,
        tx: &rusqlite::Transaction<'_>,
        reply: &run::TaskReply,
        run: i64,
    ) -> Result<(Applied, Vec<crate::dreamer::task::CueWrite>), String> {
        self.0.apply_again(tx, reply, run)
    }
    fn stands_alone(&self) -> bool {
        self.0.stands_alone()
    }
    fn pass_over(&self, tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
        self.0.pass_over(tx)
    }
    fn tried_again(&self) -> bool {
        self.0.tried_again()
    }
}

/// An answer that was lost because writing it panicked is asked for again like
/// a refused one, though the other parts moved the resume point past it.
#[tokio::test]
async fn curate_comes_back_to_a_part_whose_write_panicked() {
    let (_dir, db) = store();
    three_parts(&db);
    let settings = Settings::default();
    let stumbles = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let engine = engine_of(&db, Box::new(StumblingCurate(stumbles)), &settings);
    const ARCHIVE: Ends =
        Ends::Reply("<curate><archive id=\"1\" reason=\"one-off\" why=\"a room id\"/></curate>");
    let sent = night(
        &engine,
        &db,
        &settings,
        &[ARCHIVE, NO_CHANGE, NO_CHANGE, ARCHIVE],
    )
    .await;
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[3], sent[0]);
    assert_eq!(
        count(&db, "SELECT id FROM memories WHERE status = 'archived'"),
        1
    );
    assert_eq!(outcomes(&db), ["applied"]);
    assert_eq!(watermark(&db), None);

    // Stopped before that second try, the next run resumes behind the part
    // that was put aside, as after a refused one.
    let (_dir, db) = store();
    three_parts(&db);
    let small = Settings {
        budget_tokens: 100,
        ..Settings::default()
    };
    let stumbles = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let engine = engine_of(&db, Box::new(StumblingCurate(stumbles)), &small);
    let sent = night(
        &engine,
        &db,
        &small,
        &[Ends::Spent("<curate></curate>", 150)],
    )
    .await;
    assert_eq!(sent.len(), 1);
    assert_eq!(outcomes(&db), ["budget_stopped"]);
    assert!(watermark(&db).is_some());
}

#[tokio::test]
async fn curate_stopped_after_a_refused_part_resumes_behind_it() {
    let (_dir, db) = store();
    three_parts(&db);
    let small = Settings {
        budget_tokens: 100,
        ..Settings::default()
    };
    let engine = engine_of(&db, Box::new(Curate), &small);
    let sent = night(
        &engine,
        &db,
        &small,
        &[refused(), Ends::Spent("<curate></curate>", 150)],
    )
    .await;
    assert_eq!(sent.len(), 2);
    assert_eq!(outcomes(&db), ["budget_stopped"]);
    assert_eq!(
        watermark(&db),
        Some(json!({"category": "swe:naming", "part": 1, "after": 0}))
    );
    let sent = night(&engine, &db, &small, &[NO_CHANGE]).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].starts_with("## Curate the `NAMING` memories"));
}

/// Every part is behind the run when it comes back to the refused one, so
/// waiting for an account then would curate all of them again.
#[tokio::test]
async fn curate_does_not_start_over_for_a_wait_at_its_second_try() {
    let (_dir, db) = store();
    three_parts(&db);
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(Curate), &settings);
    let reset = now_ms() + 5 * 60_000;
    let sent = night(
        &engine,
        &db,
        &settings,
        &[
            refused(),
            NO_CHANGE,
            NO_CHANGE,
            Ends::SpentFull(reset as u64, 70),
        ],
    )
    .await;
    assert_eq!(sent.len(), 4);
    assert_eq!(outcomes(&db), ["nothing_to_do"]);
    assert_eq!(schedule(&db).1.as_deref(), Some("nothing_to_do"));
    assert_eq!(
        count(&db, "SELECT input_tokens FROM dream_task_runs"),
        70,
        "what the second try cost still counts"
    );
}

/// A connection lost at the second try says nothing about the parts that were
/// curated before it, so the run doesn't count as failed.
#[tokio::test]
async fn curate_is_not_failed_by_a_common_failure_at_its_second_try() {
    let (_dir, db) = store();
    three_parts(&db);
    let settings = Settings::default();
    let engine = engine_of(&db, Box::new(Curate), &settings);
    let archives =
        Ends::Reply("<curate><archive id=\"61\" reason=\"one-off\" why=\"a room id\"/></curate>");
    let sent = night(
        &engine,
        &db,
        &settings,
        &[
            refused(),
            archives,
            NO_CHANGE,
            Ends::Error("the connection was reset"),
        ],
    )
    .await;
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[3], sent[0]);
    assert_eq!(outcomes(&db), ["applied"]);
    assert_eq!(schedule(&db).1.as_deref(), Some("applied"));
    assert_eq!(count(&db, "SELECT failures FROM dream_schedules"), 0);
    // The run's record still says what the second try met.
    assert_eq!(
        count(
            &db,
            "SELECT json_extract(batches_json, '$[#-1].error') IS NOT NULL FROM dream_task_runs"
        ),
        1
    );
}
