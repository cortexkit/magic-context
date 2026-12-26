use super::*;
use std::cell::{Cell, RefCell};
use std::future::ready;

const MODEL: &str = "new-model";
type Reply = Option<Vec<Option<Vec<f32>>>>;

struct Fixture {
    db: ContextDb,
    _dir: tempfile::TempDir,
    clock: Cell<Instant>,
    calls: RefCell<Vec<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            db: database(dir.path()),
            _dir: dir,
            clock: Cell::new(Instant::now()),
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
        drain_memories(
            &self.db,
            project,
            MODEL,
            page_size,
            || self.clock.get(),
            |texts| {
                let reply = respond(&texts);
                self.calls.borrow_mut().push(texts);
                ready(reply)
            },
        )
        .await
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
    // The first page whole, and one text in each of the next two.
    let respond = refusing(|text| number(text) < 10 || [12, 25].contains(&number(text)));
    let split = [1; 10];
    // The first page, text by text; the second page ends the round.
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert_eq!(f.sizes(), [&[10][..], &split[..], &[10][..]].concat());
    // The second page, text by text; the third ends the round.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 9);
    assert_eq!(number(&f.calls.borrow()[0][0]), 10);
    assert_eq!(f.sizes(), [&[10][..], &split[..], &[10][..]].concat());
    // The third, and all behind it.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 19);
    assert_eq!(f.missing(), [&ids[..10], &[ids[12], ids[25]][..]].concat());
    // That round reached the end, so the next one starts at the front.
    f.calls.borrow_mut().clear();
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    assert_eq!(number(&f.calls.borrow()[0][0]), 0);
}

#[tokio::test]
async fn a_round_with_nothing_left_behind_its_start_goes_back_to_the_front() {
    let f = Fixture::new();
    let ids = f.add(PROJECT, 20);
    let respond = refusing(|text| number(text) < 10 || number(text) == 12);
    assert_eq!(f.drain(Some(PROJECT), 10, &respond).await, 0);
    // The page the next round would start at is gone, and the endpoint takes
    // everything now.
    f.db.with_connection(|conn| {
        conn.execute(
            "UPDATE memories SET status = 'archived' WHERE id > ?1",
            [ids[9]],
        )
        .unwrap()
    });
    assert_eq!(f.run(Some(PROJECT), all).await, 10);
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
