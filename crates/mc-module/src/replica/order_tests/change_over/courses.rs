use super::*;
use crate::replica::{removal, test_support::box_of};
use mc_db::shared_changes::test_support::{shared_versions, TransitionHub};

// Reproducible variation of computer count, active writer, conversion order,
// and the interruption point, without sharing random state with the stores.
fn choose(state: &mut u64, count: usize) -> usize {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
    (*state >> 32) as usize % count
}

async fn run(seed: u64) {
    let mut random = seed;
    let hub = InMemoryHub::new();
    let size = 2 + choose(&mut random, 4);
    let computers: Vec<_> = (1..=size).map(|id| Computer::new(&hub, id as u8)).collect();
    let author = choose(&mut random, size);
    let peer = (author + 1) % size;
    let mut order: Vec<_> = (0..size).collect();
    for last in (1..size).rev() {
        order.swap(last, choose(&mut random, last + 1));
    }
    let initiator = &computers[author];
    let other = &computers[peer];
    for text in [
        "Person's original.",
        "A memory to delete.",
        "A reviewed leftover.",
        "A fact that moves.",
        "A source fact.",
    ] {
        memory(initiator, "pj-a", text);
    }
    initiator.sync().await;
    for computer in &computers {
        computer.sync().await;
    }

    let key = |predicate: &str| {
        initiator.value::<String>(&format!(
            "SELECT global_id FROM memories WHERE content='{predicate}'"
        ))
    };
    let person = key("Person''s original.");
    let deleted = key("A memory to delete.");
    let removed = key("A reviewed leftover.");
    let moved = key("A fact that moves.");
    let source = key("A source fact.");
    let cut = last(&hub);
    let delete_here = (seed & 1) == 0;
    let remove_before_begin = (seed & 2) == 0;

    let target = person::Target {
        id: initiator.value(&format!(
            "SELECT id FROM memories WHERE global_id='{person}'"
        )),
        revision: initiator.value(&format!(
            "SELECT revision FROM memories WHERE global_id='{person}'"
        )),
    };
    initiator
        .db
        .with_connection(|conn| {
            person::edit(
                conn,
                &person_owner(),
                target,
                &person::Edit {
                    content: Some("Person's final text.".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    dreamer_writes(other, 1 + (seed % 11) as i64, &format!(
        "UPDATE memories SET content='Unseen nightly text.', normalized_hash='nightly' WHERE global_id='{person}'"
    ));
    other.execute(&format!("UPDATE memories SET level='workspace',owner_id='new-home',
        merged_from=json_array((SELECT id FROM memories WHERE global_id='{source}')) WHERE global_id='{moved}'"));
    if delete_here {
        other.execute(&format!("DELETE FROM memories WHERE global_id='{deleted}'"));
    }
    memory(other, "pj-a", "Created while other computers were offline.");

    let remove = |settled: bool| {
        other.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            let id: i64 = tx
                .query_row(
                    "SELECT id FROM memories WHERE global_id=?1",
                    [&removed],
                    |row| row.get(0),
                )
                .unwrap();
            let digest = removal::content_digest(&tx, "memory", id).unwrap().unwrap();
            assert_eq!(
                removal::settled_digest(&tx, "memory", id, &removed)
                    .unwrap()
                    .as_deref(),
                settled.then_some(digest.as_str())
            );
            let box_id = box_of(peer as u8 + 1);
            assert_eq!(
                removal::delete_reviewed(
                    &tx,
                    removal::Reviewed {
                        removal: "fixture",
                        project: "pj-a",
                        computer: &box_id,
                        shared_with: std::slice::from_ref(&box_id),
                        table: "memories",
                        global: &removed,
                        digest: &digest,
                    }
                )
                .unwrap(),
                Some(settled)
            );
            tx.commit().unwrap();
        });
    };
    if remove_before_begin {
        remove(true);
    }

    let mut candidates = Vec::new();
    let mut next = TransitionHub::new(seed);
    for index in order {
        let computer = &computers[index];
        let db = &computer.db;
        begin(
            db,
            OldStream {
                last_seq: cut,
                gap: false,
            },
        )
        .unwrap();
        if index == peer && !remove_before_begin {
            remove(false);
        }
        let steps = 1 + choose(&mut random, 8);
        for _ in 0..steps {
            if convert(db, 1).unwrap() {
                break;
            }
        }
        if index == peer && !delete_here {
            other.execute(&format!("DELETE FROM memories WHERE global_id='{deleted}'"));
        }
        if index == author {
            computer.execute(&format!(
                "UPDATE memories SET importance=56 WHERE global_id='{person}'"
            ));
        }
        // A newly opened connection recovers the checkpoint, with no pending
        // Rust objects from the conversion calls that came before it.
        let reopened = crate::context_db::ContextDb::open(&db.path).unwrap();
        while !convert(&reopened, 1 + choose(&mut random, 3)).unwrap() {}
        assert!(finish(&reopened).unwrap().is_some(), "seed {seed}");
        candidates.extend(pending_versions(db.clone()));
        next.join(db.clone(), box_of(index as u8 + 1));
        next.rest();
        if index == peer && !remove_before_begin {
            remove(true);
            candidates.extend(pending_versions(db.clone()));
            next.rest();
        }
    }

    let mut reference = std::collections::BTreeMap::new();
    for version in &candidates {
        let highest = reference.entry(version.id()).or_insert(version);
        if version.rank() == highest.rank() {
            assert_eq!(
                version, *highest,
                "seed {seed}: equal rank must name equal content"
            );
        }
        if version.rank() > highest.rank() {
            *highest = version;
        }
    }
    assert_eq!(reference.len(), 6, "seed {seed}: no identity disappeared");
    for computer in &computers {
        let versions = shared_versions(&computer.db);
        assert_eq!(
            versions.iter().collect::<Vec<_>>(),
            reference.values().copied().collect::<Vec<_>>(),
            "seed {seed}"
        );
        assert!(
            computer.live().contains(&"Person's final text.".to_owned()),
            "seed {seed}"
        );
        assert!(
            !computer
                .live()
                .iter()
                .any(|text| text == "A memory to delete."),
            "seed {seed}"
        );
        assert!(
            computer
                .live()
                .contains(&"Created while other computers were offline.".to_owned()),
            "seed {seed}"
        );
    }
    assert!(
        !other.live().contains(&"A reviewed leftover.".to_owned()),
        "seed {seed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn generated_change_over_courses() {
    courses(0..100).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "long conversion proof"]
async fn two_thousand_change_over_courses() {
    let seeds = match std::env::var("MC_CHANGE_OVER_PROOF_SHARD") {
        Ok(shard) => {
            let shard: u64 = shard.parse().expect("proof shard must be 0 through 3");
            assert!(shard < 4, "proof shard must be 0 through 3");
            let start = 100 + 500 * shard;
            start..start + 500
        }
        Err(std::env::VarError::NotPresent) => 100..2100,
        Err(error) => panic!("invalid proof shard: {error}"),
    };
    eprintln!("change-over proof seeds: {seeds:?}");
    courses(seeds).await;
}

async fn courses(seeds: std::ops::Range<u64>) {
    let mut tasks = tokio::task::JoinSet::new();
    for seed in seeds {
        tasks.spawn(run(seed));
        if tasks.len() == 8 {
            tasks
                .join_next()
                .await
                .expect("a course is running")
                .unwrap();
        }
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
}
