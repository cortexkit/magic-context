use std::collections::{BTreeMap, HashSet};

use super::*;
use crate::sql_work::SqlWork;

fn commit(number: u64, message: &str) -> Commit {
    Commit {
        sha: format!("{number:040x}"),
        message: message.to_owned(),
        author: (!number.is_multiple_of(3)).then(|| format!("person-{number}@example.com")),
        committed_at_ms: 1_700_000_000_000 + (number % 7) as i64 * 60_000,
    }
}

/// The counts a store owes for `batch`, worked out from everything the
/// project already holds: what the store did before it asked for each commit
/// on its own.
fn expected(
    known: &mut BTreeMap<String, (String, i64)>,
    batch: &[Commit],
    max: usize,
) -> (usize, usize, usize) {
    let mut existing: HashSet<String> = known.keys().cloned().collect();
    let (mut inserted, mut updated) = (0, 0);
    for commit in batch {
        if known
            .get(&commit.sha)
            .is_some_and(|(message, _)| *message == commit.message)
        {
            continue;
        }
        known.insert(
            commit.sha.clone(),
            (commit.message.clone(), commit.committed_at_ms),
        );
        if existing.contains(&commit.sha) {
            updated += 1;
        } else {
            inserted += 1;
            existing.insert(commit.sha.clone());
        }
    }
    let mut newest: Vec<_> = known
        .iter()
        .map(|(sha, (_, at))| (*at, sha.clone()))
        .collect();
    newest.sort_by(|left, right| right.cmp(left));
    let evicted = newest.split_off(max.min(newest.len()));
    for (_, sha) in &evicted {
        known.remove(sha);
    }
    (inserted, updated, evicted.len())
}

#[test]
fn a_store_counts_inserted_updated_and_evicted_commits_as_before() {
    let dir = scratch("commit-counts");
    let db = database(&dir);
    let mut held: [BTreeMap<String, (String, i64)>; 2] = Default::default();
    let mut random = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |below: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % below
    };
    let mut seen = [0; 3];
    for round in 0..200 {
        // Few numbers and texts, so batches repeat commits already stored,
        // rewrite some of them, and name one twice.
        let batch: Vec<Commit> = (0..next(12))
            .map(|_| commit(next(40), &format!("subject {}", next(3))))
            .collect();
        let max = 10 + next(25);
        // Two projects share the numbers; neither counts the other's rows.
        let project = next(2) as usize;
        let name = ["pj-one", "pj-two"][project];
        let counts = db
            .with_connection(|conn| store_commits(conn, name, &batch, max, round))
            .unwrap();
        assert_eq!(
            counts,
            expected(&mut held[project], &batch, max as usize),
            "round {round}"
        );
        for (total, count) in seen.iter_mut().zip([counts.0, counts.1, counts.2]) {
            *total += count;
        }
        let stored: BTreeMap<String, (String, i64)> = db.with_connection(|conn| {
            conn.prepare(
                "SELECT sha, message, committed_at FROM git_commits WHERE project_path = ?1",
            )
            .unwrap()
            .query_map([name], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        });
        assert_eq!(stored, held[project], "round {round}");
    }
    assert!(seen.iter().all(|total| *total > 50), "{seen:?}");
}

#[test]
fn storing_commits_reads_only_the_ones_it_was_given() {
    let dir = scratch("commit-work");
    let db = database(&dir);
    let held: Vec<Commit> = (0..2_000)
        .map(|number| commit(number, "a stored commit"))
        .collect();
    let new: Vec<Commit> = (2_000..2_005)
        .map(|number| commit(number, "a new commit"))
        .collect();
    db.with_connection(|conn| {
        store_commits(conn, PROJECT, &held, 20_000, 1).unwrap();
        let work = SqlWork::watch(conn);
        assert_eq!(
            store_commits(conn, PROJECT, &new, 20_000, 2).unwrap(),
            (5, 0, 0)
        );
        // The search index reads a few rows of its own for each new commit.
        let read = work.take().rows;
        assert!(read < 500, "{read}");
        assert_eq!(
            store_commits(conn, PROJECT, &[], 20_000, 3).unwrap(),
            (0, 0, 0)
        );
        // The one row is the count that the cap is checked against.
        assert_eq!(work.take().rows, 1);
    });
}

/// Git's answer is refused past the limit and taken whole at it.
#[test]
fn a_git_answer_over_the_limit_is_refused() {
    let dir = scratch("too-much");
    let repo = repository(&dir, &[]);
    for (extra, expected) in [
        (0, Ok(GIT_MAX_OUTPUT)),
        (1, Err("git log printed too much".to_owned())),
    ] {
        std::fs::write(repo.join("big"), vec![b'a'; GIT_MAX_OUTPUT + extra]).unwrap();
        let args = ["hash-object", "-w", "big"].map(str::to_owned);
        let blob = run_git(&repo, &args).unwrap();
        let args = ["cat-file", "blob", blob.trim()].map(str::to_owned);
        assert_eq!(run_git(&repo, &args).map(|text| text.len()), expected);
    }
}
