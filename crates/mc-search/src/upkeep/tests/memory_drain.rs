use super::*;
use std::cell::{Cell, RefCell};
use std::future::ready;
use tokio::time::Instant;

const MODEL: &str = "new-model";
type Reply = Option<Vec<Option<Vec<f32>>>>;

struct Fixture {
    db: ContextDb,
    _dir: tempfile::TempDir,
    started: Instant,
    clock: Cell<Instant>,
    /// How long the computer slept, which only the wall clock counts.
    slept: Cell<Duration>,
    calls: RefCell<Vec<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        Self {
            db: database(dir.path()),
            _dir: dir,
            started,
            clock: Cell::new(started),
            slept: Cell::default(),
            calls: RefCell::default(),
        }
    }

    fn add(&self, project: &str, n: usize) -> Vec<i64> {
        (0..n)
            .map(|index| {
                add_memory(
                    &self.db,
                    project,
                    &format!("{project} fact {index}"),
                    "active",
                )
            })
            .collect()
    }

    async fn run(&self, project: Option<&str>, respond: impl Fn(&[String]) -> Reply) -> usize {
        self.drain(project, MEMORY_PAGE, |texts| {
            respond(texts).ok_or(DocumentsFailure::Failed)
        })
        .await
    }

    async fn drain(
        &self,
        project: Option<&str>,
        page_size: usize,
        respond: impl Fn(&[String]) -> Result<Vectors, DocumentsFailure>,
    ) -> usize {
        let report = self.drain_report(project, page_size, respond).await;
        report.log_budget(project.unwrap_or(WORKSPACE_SCOPE));
        report.embedded
    }

    async fn drain_report(
        &self,
        project: Option<&str>,
        page_size: usize,
        respond: impl Fn(&[String]) -> Result<Vectors, DocumentsFailure>,
    ) -> MemoryReport {
        drain_memories(
            &self.db,
            project,
            &Asked::new(MODEL.to_owned(), 512),
            page_size,
            || self.moment(),
            |texts| {
                let reply = respond(&texts);
                self.calls.borrow_mut().push(texts);
                ready(reply)
            },
        )
        .await
    }

    fn moment(&self) -> Moment {
        let running = self.clock.get();
        let passed = running - self.started + self.slept.get();
        Moment {
            running,
            wall_ms: 1_800_000_000_000 + passed.as_millis() as i64,
        }
    }

    fn sizes(&self) -> Vec<usize> {
        self.calls.borrow().iter().map(Vec::len).collect()
    }

    fn missing(&self) -> Vec<i64> {
        self.db.with_connection(|conn| {
            conn.prepare(
                "SELECT id FROM memories WHERE id NOT IN
                 (SELECT memory_id FROM memory_embeddings WHERE model_id = ?1) ORDER BY id",
            )
            .unwrap()
            .query_map([MODEL], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        })
    }
}

fn vector() -> Vec<f32> {
    vec![1.0, 0.0]
}

fn all(texts: &[String]) -> Reply {
    Some(texts.iter().map(|_| Some(vector())).collect())
}

#[tokio::test]
async fn drains_all_missing_memories_then_makes_no_call() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 150);
    f.db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memory_embeddings (memory_id, model_id, embedding) VALUES (?1, 'old-model', ?2)",
            params![ids[0], encode(&vector())],
        ).unwrap();
    });
    assert_eq!(f.run(Some(PROJECT), all).await, 150);
    assert_eq!(f.sizes(), [64, 64, 22]);
    assert!(f.missing().is_empty());
    assert_eq!(f.run(Some(PROJECT), all).await, 0);
    assert_eq!(f.sizes(), [64, 64, 22], "no call on a caught-up round");
}

#[tokio::test]
async fn count_budget_caps_attempts_even_when_vectors_are_missing() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 5_017);
    let logs = crate::test_log::capture();
    let saved = f
        .run(Some(PROJECT), |texts| {
            if texts[0] == format!("{PROJECT} fact 0") {
                Some(vec![None; texts.len()])
            } else {
                all(texts)
            }
        })
        .await;
    assert_eq!(
        f.sizes().iter().sum::<usize>(),
        5_000,
        "count budget must stop at 5,000 attempted rows, including failed items"
    );
    assert_eq!(f.sizes().last(), Some(&8), "clip the final page");
    assert_eq!(saved, 4_936);
    let expected = [&ids[..64], &ids[5_000..]].concat();
    assert_eq!(f.missing(), expected);
    assert_eq!(logs.count("ck-mc: memory embedding drain reached its round budget scope=pj-upkeep embedded_count=4936 remaining_count=81"), 1, "{}", logs.text());
}

#[tokio::test]
async fn time_budget_stops_between_pages_and_keeps_the_in_flight_page() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 150);
    assert_eq!(
        f.run(Some(PROJECT), |texts| {
            let elapsed = if f.calls.borrow().is_empty() { 59 } else { 2 };
            f.clock.set(f.clock.get() + Duration::from_secs(elapsed));
            all(texts)
        })
        .await,
        128,
        "time budget must save the page already in flight but not start a third page"
    );
    assert_eq!(f.sizes(), [64, 64]);
    assert_eq!(f.missing(), &ids[128..]);
}

#[tokio::test]
async fn a_missing_item_is_attempted_once_per_round() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 150);
    let never = format!("{PROJECT} fact 0");
    let respond = |texts: &[String]| {
        Some(
            texts
                .iter()
                .map(|text| (text != &never).then(vector))
                .collect(),
        )
    };
    assert_eq!(
        f.run(Some(PROJECT), respond).await,
        149,
        "later memories must get vectors even when the first row cannot"
    );
    assert_eq!(
        f.sizes(),
        [64, 64, 22],
        "the cursor must pass the failed item for the rest of the round"
    );
    assert_eq!(f.missing(), [ids[0]]);
    f.calls.borrow_mut().clear();
    assert_eq!(f.run(Some(PROJECT), respond).await, 0);
    assert_eq!(
        *f.calls.borrow(),
        [vec![never]],
        "the next round retries just the failed item, once"
    );
    assert_eq!(f.missing(), [ids[0]]);
}

#[tokio::test]
async fn a_page_of_missing_items_does_not_starve_later_rows() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 150);
    let blocked: Vec<_> = (0..64).map(|i| format!("{PROJECT} fact {i}")).collect();
    let respond = |texts: &[String]| {
        Some(
            texts
                .iter()
                .map(|text| (!blocked.contains(text)).then(vector))
                .collect(),
        )
    };
    assert_eq!(
        f.run(Some(PROJECT), respond).await,
        86,
        "later rows must not starve behind a whole page of missing items"
    );
    assert_eq!(f.sizes(), [64, 64, 22]);
    assert_eq!(f.missing(), &ids[..64]);
}

#[tokio::test]
async fn the_first_page_refusal_ends_the_drain() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 150);
    let saved = f
        .run(Some(PROJECT), |texts| {
            if f.calls.borrow().len() == 1 {
                None
            } else {
                all(texts)
            }
        })
        .await;
    assert_eq!(
        f.sizes(),
        [64, 64],
        "refusal must be the last provider call of the round"
    );
    assert_eq!(saved, 64);
    assert_eq!(f.missing(), &ids[64..]);
}

#[tokio::test]
async fn an_edit_during_embedding_does_not_save_a_stale_vector_or_stop_the_drain() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 150);
    let saved = f
        .run(Some(PROJECT), |texts| {
            if f.calls.borrow().is_empty() {
                f.db.with_connection(|conn| {
                    conn.execute(
                        "UPDATE memories SET content = 'edited', normalized_hash = 'edited' WHERE id = ?1",
                        [ids[0]],
                    ).unwrap();
                });
            }
            all(texts)
        })
        .await;
    assert_eq!(saved, 149);
    assert_eq!(f.sizes(), [64, 64, 22]);
    assert_eq!(
        f.missing(),
        [ids[0]],
        "the old vector must not be saved for the edited text"
    );
    assert_eq!(f.run(Some(PROJECT), all).await, 1);
    assert_eq!(f.calls.borrow().last().unwrap(), &["edited"]);
}

#[tokio::test]
async fn project_and_workspace_drains_stay_in_their_own_scope() {
    let f = Fixture::new();
    let project = f.add(PROJECT, 70);
    let other = f.add("pj-other", 2);
    let workspace = f.add("pj-dormant", 69);
    f.db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET level = 'workspace', owner_id = 'team', source_project_id = owner_id
             WHERE owner_id = 'pj-dormant'",
            [],
        )
        .unwrap();
    });
    assert_eq!(f.run(Some(PROJECT), all).await, 70);
    assert_eq!(f.missing(), [&other[..], &workspace[..]].concat());

    f.db.with_connection(|conn| {
        conn.execute("DELETE FROM memory_embeddings", []).unwrap();
    });
    assert_eq!(f.run(None, all).await, 69);
    assert_eq!(f.missing(), [&project[..], &other[..]].concat());
    assert_eq!(f.sizes(), [64, 6, 64, 5]);
}

/// An answer that refuses any request with a text `refused` names.
fn refusing(
    refused: impl Fn(&str) -> bool,
) -> impl Fn(&[String]) -> Result<Vectors, DocumentsFailure> {
    move |texts| {
        if texts.iter().any(|text| refused(text)) {
            Err(DocumentsFailure::Refused)
        } else {
            Ok(all(texts).unwrap())
        }
    }
}

/// The number at the end of a [`Fixture::add`] text.
fn number(text: &str) -> usize {
    text.rsplit(' ').next().unwrap().parse().unwrap()
}

#[tokio::test]
async fn a_refused_page_goes_again_text_by_text_and_the_round_goes_on() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 25);
    let respond = refusing(|text| number(text) == 3);
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 24);
    let split = [1; 10];
    assert_eq!(f.sizes(), [&[10][..], &split[..], &[10, 5][..]].concat());
    assert_eq!(f.missing(), [ids[3]]);
    // The next round asks for the refused text again, once.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert_eq!(f.sizes(), [1]);
}

#[tokio::test]
async fn a_round_splits_one_refused_page_and_the_next_round_starts_at_the_second() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 40);
    // All of the first page but one, and one text in each of the next two.
    let respond = refusing(|text| number(text) < 9 || [12, 25].contains(&number(text)));
    let split = [1; 10];
    // The first page, text by text; the second page ends the round.
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 1);
    assert_eq!(f.sizes(), [&[10][..], &split[..], &[10][..]].concat());
    // The second page, text by text; the third ends the round.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 9);
    assert_eq!(number(&f.calls.borrow()[0][0]), 10);
    assert_eq!(f.sizes(), [&[10][..], &split[..], &[10][..]].concat());
    // The third, and all behind it.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 19);
    assert_eq!(f.missing(), [&ids[..9], &[ids[12], ids[25]][..]].concat());
    // That round reached the end, so the next one starts at the front.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert_eq!(number(&f.calls.borrow()[0][0]), 0);
}

#[tokio::test]
async fn a_round_with_nothing_left_behind_its_start_goes_back_to_the_front() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 20);
    let respond = refusing(|text| number(text) < 9 || number(text) == 12);
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 1);
    // The page the next round would start at is gone, and the endpoint takes
    // everything now.
    f.db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET status = 'archived' WHERE id > ?1",
            [ids[9]],
        )
        .unwrap()
    });
    assert_eq!(f.run(Some(PROJECT), all).await, 9);
}

/// Not one text of a page got a vector, so the endpoint most likely refuses
/// everything. The round ends there, and for six hours a refused page costs
/// its one request, also one that holds a single text.
#[tokio::test]
async fn an_endpoint_that_refuses_a_whole_page_is_not_asked_text_by_text_for_six_hours() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 45);
    let respond = refusing(|_| true);
    let split: Vec<usize> = [&[10][..], &[1; 10][..]].concat();
    let start = f.clock.get();
    for (after, first, sizes) in [
        (Duration::ZERO, 0, &split[..]),
        (Duration::from_secs(1), 10, &[10][..]),
        (SPLIT_PAUSE - Duration::from_secs(1), 20, &[10][..]),
        (SPLIT_PAUSE, 30, &split[..]),
        (SPLIT_PAUSE, 40, &[5][..]),
        // From the front again. The first page's texts are left out, all but
        // the one that takes the archived one's place in it.
        (SPLIT_PAUSE, 10, &[1][..]),
    ] {
        f.clock.set(start + after);
        if sizes == [1] {
            f.db.with_connection(|conn| {
                conn.execute(
                    "UPDATE memories SET status = 'archived' WHERE id = ?1",
                    [ids[0]],
                )
                .unwrap()
            });
        }
        f.calls.borrow_mut().clear();
        assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
        assert_eq!(f.sizes(), sizes, "{after:?}, from {first}");
        assert_eq!(number(&f.calls.borrow()[0][0]), first, "{after:?}");
    }
}

/// The endpoint works but refuses the few texts that have no vector yet. A
/// memory saved after that shares their page and still gets its vector at
/// once. The refused ones are asked for again after twelve hours.
#[tokio::test]
async fn texts_that_were_all_refused_do_not_hold_back_a_new_one() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 2);
    let respond = refusing(|text| number(text) < 2);
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert_eq!(f.sizes(), [2, 1, 1]);
    // This round starts behind them and finds nothing, so it goes on from the
    // front, where they are left out.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert!(f.sizes().is_empty());
    add_memory(&f.db, PROJECT, "a new fact 7", "active");
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 1);
    assert_eq!(*f.calls.borrow(), [["a new fact 7"]]);
    assert_eq!(f.missing(), ids);
    f.calls.borrow_mut().clear();
    f.clock.set(f.clock.get() + REFUSED_TEXT_PAUSE);
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert_eq!(f.sizes(), [2, 1, 1]);
}

/// The computer sleeps through both pauses. They are over when it wakes.
#[tokio::test]
async fn the_pauses_after_a_refusal_count_the_hours_the_computer_slept() {
    let f = Fixture::new();
    f.add(PROJECT, 2);
    let respond = refusing(|_| true);
    f.drain(Some(PROJECT), 10, &respond).await;
    assert_eq!(f.sizes(), [2, 1, 1]);
    f.calls.borrow_mut().clear();
    f.slept.set(REFUSED_TEXT_PAUSE);
    f.drain(Some(PROJECT), 10, &respond).await;
    assert_eq!(f.sizes(), [2, 1, 1]);
}

/// Two projects each have texts the endpoint refuses. The first one's start
/// the pause; when it is over, they don't start the next one before the other
/// project's page was sent text by text.
#[tokio::test]
async fn one_projects_refused_texts_do_not_hold_back_another_project_for_good() {
    let f = Fixture::new();
    f.add(PROJECT, 2);
    let other = f.add("pj-other", 3);
    let respond = refusing(|text| number(text) < 2);
    f.drain(Some(PROJECT), 10, &respond).await;
    f.drain(Some("pj-other"), 10, &respond).await;
    assert_eq!(f.sizes(), [2, 1, 1, 3]);
    f.calls.borrow_mut().clear();
    f.clock.set(f.clock.get() + SPLIT_PAUSE);
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert_eq!(f.drain(Some("pj-other"), 10, &respond).await, 1);
    assert_eq!(f.sizes(), [3, 1, 1, 1]);
    assert!(!f.missing().contains(&other[2]));
}

#[tokio::test]
async fn a_failure_between_single_texts_keeps_what_came_before_it() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 25);
    let respond = |texts: &[String]| match texts {
        [text] if number(text) == 6 => Err(DocumentsFailure::Failed),
        texts => refusing(|text| number(text) == 3)(texts),
    };
    assert_eq!(f.drain(Some(PROJECT), 10, respond).await, 5);
    assert_eq!(f.sizes(), [10, 1, 1, 1, 1, 1, 1, 1]);
    assert_eq!(f.missing(), [&[ids[3]][..], &ids[6..]].concat());
}

#[tokio::test]
async fn the_time_budget_holds_between_single_texts() {
    let f = Fixture::new();
    f.add(PROJECT, 25);
    let respond = |texts: &[String]| {
        f.clock.set(f.clock.get() + Duration::from_secs(20));
        refusing(|text| number(text) == 9)(texts)
    };
    assert_eq!(f.drain(Some(PROJECT), 10, respond).await, 2);
    assert_eq!(f.sizes(), [10, 1, 1]);
}

#[tokio::test(start_paused = true)]
async fn memory_backlog_requires_saves_and_a_budget_stop_with_missing_rows() {
    let f = Fixture::new();
    f.add(PROJECT, 3);
    let clock = &f.clock;
    let report = f
        .drain_report(Some(PROJECT), 1, |texts| {
            clock.set(clock.get() + MEMORY_DRAIN_DEADLINE);
            Ok(all(texts).unwrap())
        })
        .await;
    assert_eq!(report.embedded, 1);
    assert!(report.backlog(), "a time budget can leave usable work");

    // At the budget boundary, a failed request still ends on failure, not on
    // the budget. A successful answer with no usable vector is not progress.
    for failure in [
        None,
        Some(DocumentsFailure::Failed),
        Some(DocumentsFailure::Refused),
    ] {
        let report = f
            .drain_report(Some(PROJECT), 1, |texts| {
                clock.set(clock.get() + MEMORY_DRAIN_DEADLINE);
                failure.map_or_else(|| Ok(vec![None; texts.len()]), Err)
            })
            .await;
        assert_eq!(report.embedded, 0);
        assert!(!report.backlog(), "{failure:?}");
    }
    let report = f
        .drain_report(Some(PROJECT), 2, |texts| {
            clock.set(clock.get() + MEMORY_DRAIN_DEADLINE);
            Ok(all(texts).unwrap())
        })
        .await;
    assert_eq!(report.embedded, 2);
    assert!(!report.backlog(), "the last batch can land on the deadline");
}

#[tokio::test(start_paused = true)]
async fn a_request_failure_after_saves_is_not_a_budget_stop() {
    for failure in [DocumentsFailure::Refused, DocumentsFailure::Failed] {
        let f = Fixture::new();
        f.add(PROJECT, 5);
        let report = f
            .drain_report(Some(PROJECT), 2, |texts| {
                if number(&texts[0]) < 2 {
                    Ok(all(texts).unwrap())
                } else {
                    if f.calls
                        .borrow()
                        .last()
                        .is_some_and(|request| request.len() == 1)
                        || failure == DocumentsFailure::Failed
                    {
                        f.clock.set(f.clock.get() + MEMORY_DRAIN_DEADLINE);
                    }
                    Err(failure)
                }
            })
            .await;
        assert_eq!(report.embedded, 2);
        assert!(
            !report.backlog(),
            "{failure:?} ends the round even at the deadline"
        );
    }
}
