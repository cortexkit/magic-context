//! Several computers change the same memories at the same time, through the
//! real writers, and exchange versions in any order.

use std::collections::BTreeMap;

use mc_share::{test_support::SimTime, Runtime};

use super::{generated::computer, *};
use crate::memory_writes::{
    person::{self, Edit, OwnerRef, Status, Target},
    Operation, Writer,
};

const TEXTS: [&str; 4] = [
    "Build the workspace before every deploy.",
    "Every deploy needs an approved reviewer.",
    "Keep the release notes next to the code.",
    "Run the long tests on the build server.",
];

fn pick(rt: &mut SimTime, below: usize) -> usize {
    (rt.random() % below as u128) as usize
}

struct Picked {
    target: Target,
    global: String,
    owner: OwnerRef,
}

fn some_row(node: &Computer, rt: &mut SimTime) -> Option<Picked> {
    node.db.with_connection(|conn| {
        let rows = conn
            .prepare(
                "SELECT id, revision, global_id, level, owner_id FROM memories ORDER BY global_id",
            )
            .unwrap()
            .query_map([], |r| {
                Ok(Picked {
                    target: Target {
                        id: r.get(0)?,
                        revision: r.get(1)?,
                    },
                    global: r.get(2)?,
                    owner: OwnerRef {
                        level: r.get(3)?,
                        owner_id: r.get(4)?,
                    },
                })
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let count = rows.len();
        rows.into_iter().nth(pick(rt, count.max(1)))
    })
}

/// One edit through a real writer where there is one. A writer may refuse
/// (the fact is held already, the row is archived): then nothing happened.
fn act(node: &Computer, rt: &mut SimTime, made: &mut usize) -> String {
    let text = TEXTS[pick(rt, TEXTS.len())];
    let action = pick(rt, 14);
    let Some(row) = some_row(node, rt).filter(|_| action != 0) else {
        *made += 1;
        let id = format!("{:02x}.n{made}", pick(rt, 256));
        let done = node.db.with_connection(|conn| {
            conn.execute("INSERT INTO memories(global_id, level, owner_id, category, origin_category, content,
                normalized_hash, importance, first_seen_at, last_seen_at, created_at, updated_at, status)
                VALUES (?1, 'project', 'p', 'swe:architecture', 'ARCHITECTURE', ?2, ?3, 10, 1, 1, 1, 1, 'active')",
                params![id, text, normalized_hash(text)])
        });
        return format!("create {id} {text:?}: {}", done.is_ok());
    };
    let Picked {
        target,
        global,
        owner,
    } = row;
    let other = some_row(node, rt).unwrap();
    let run = |sql: &str| {
        node.db
            .with_connection(|conn| conn.execute_batch(sql).is_ok())
    };
    let status = |change| {
        node.db
            .with_connection(|conn| person::set_status(conn, &owner, &[target], change).is_ok())
    };
    let agent = |operation, rows: &[(i64, i64)], content| {
        node.db.with_connection(|conn| {
            memory_writes::mutate(
                conn,
                &Writer {
                    harness: "oc2",
                    session: "session",
                    project: "p",
                    authority: None,
                    line: None,
                },
                &memory_writes::Change {
                    operation,
                    targets: rows,
                    content,
                    category: None,
                    reason: Some("an invented reason"),
                },
            )
            .is_ok_and(|receipt| receipt.applied)
        })
    };
    let night = |sql: String, lease: i64| {
        node.db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            replica_writer::name_writer(&tx, "dreamer", Some(10), &[("dreamer.p".into(), lease)])
                .unwrap();
            let done = tx.execute_batch(&sql).is_ok();
            replica_writer::unname_writer(&tx).unwrap();
            if done {
                tx.commit().unwrap();
            }
            done
        })
    };
    let lease = pick(rt, 9) as i64 + 1;
    let (name, done) = match action {
        1 | 2 => (
            format!("person edits {text:?}"),
            node.db.with_connection(|conn| {
                person::edit(
                    conn,
                    &owner,
                    target,
                    &Edit {
                        content: Some(text.into()),
                        ..Edit::default()
                    },
                )
                .is_ok()
            }),
        ),
        3 => ("person archives".into(), status(Status::Archive)),
        4 => ("person restores".into(), status(Status::Restore)),
        5 => (
            format!("agent updates {text:?}"),
            agent(
                Operation::Update,
                &[(target.id, target.revision)],
                Some(text),
            ),
        ),
        6 => (
            "agent archives".into(),
            agent(Operation::Archive, &[(target.id, target.revision)], None),
        ),
        7 => (
            format!("agent merges with {} into {text:?}", other.global),
            other.target.id != target.id
                && agent(
                    Operation::Merge,
                    &[
                        (target.id, target.revision),
                        (other.target.id, other.target.revision),
                    ],
                    Some(text),
                ),
        ),
        8 => (
            format!("night {lease} importance"),
            night(
                format!(
                    "UPDATE memories SET importance = {} WHERE id = {}",
                    pick(rt, 90),
                    target.id
                ),
                lease,
            ),
        ),
        9 => (
            format!("night {lease} archives for {}", other.global),
            other.target.id != target.id
                && night(
                    format!("UPDATE memories SET status = 'archived', superseded_by_memory_id = {} WHERE id = {} AND status IS NOT 'archived'",
                        other.target.id, target.id),
                    lease,
                ),
        ),
        10 => (
            format!("conflict with {}", other.global),
            other.target.id != target.id
                && run(&format!(
                    "INSERT INTO memory_conflict_links(left_id, right_id, decision_key) VALUES (min({0},{1}), max({0},{1}), 'k')",
                    target.id, other.target.id
                )),
        ),
        11 => (
            "conflicts undone".into(),
            run(&format!(
                "DELETE FROM memory_conflict_links WHERE {} IN (left_id, right_id)",
                target.id
            )),
        ),
        12 => (
            "moved".into(),
            run(&format!(
                "UPDATE memories SET owner_id = CASE owner_id WHEN 'p' THEN 'q' ELSE 'p' END WHERE id = {}",
                target.id
            )),
        ),
        _ => (
            "person deletes".into(),
            pick(rt, 3) == 0
                && node.db.with_connection(|conn| {
                    let Some(memory) = memory_writes::get_memory(conn, target.id).unwrap() else {
                        return false;
                    };
                    let rows = [person::DeleteTarget::from(&memory)];
                    let approved =
                        person::Approval::approved_by_operator_confirm(&owner, "delete", &rows);
                    person::delete(conn, &owner, &rows, approved, "delete").is_ok()
                }),
        ),
    };
    format!("{global}: {name}: {done}")
}

fn versions(node: &Computer) -> Vec<Version> {
    while node.store.settle_local(200).unwrap() != 0 {}
    node.db.with_connection(|conn| {
        let ids = conn
            .prepare("SELECT id FROM shared_rows ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        ids.iter()
            .map(|id| {
                records::get_row(conn, id)
                    .unwrap()
                    .winner()
                    .unwrap()
                    .clone()
            })
            .collect()
    })
}

/// What a person or an agent can see here, without this computer's numbers.
fn visible(node: &Computer) -> BTreeMap<String, Vec<String>> {
    node.db.with_connection(|conn| {
        let id = |column: &str| format!("(SELECT global_id FROM memories x WHERE x.id = {column})");
        let sql = format!(
            "SELECT m.global_id, m.level || '/' || m.owner_id, m.category, m.content, COALESCE(m.status,'-'),
                    CAST(m.importance AS TEXT), COALESCE({}, '-'), COALESCE({}, '-'),
                    COALESCE((SELECT group_concat(g, ',') FROM (SELECT {} g FROM json_each(COALESCE(m.merged_from,'[]')) j ORDER BY g)), '-'),
                    COALESCE((SELECT group_concat(g, ',') FROM (SELECT {} g FROM memory_successor_links s WHERE s.successor_id = m.id ORDER BY g)), '-'),
                    COALESCE((SELECT group_concat(g, ',') FROM (SELECT {} g FROM memory_conflict_links c WHERE m.id IN (c.left_id, c.right_id) ORDER BY g)), '-')
               FROM memories m",
            id("m.superseded_by_memory_id"),
            id("m.overrides_memory_id"),
            id("j.value"),
            id("s.source_id"),
            id("CASE WHEN c.left_id = m.id THEN c.right_id ELSE c.left_id END"),
        );
        conn.prepare(&sql)
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (1..11)
                        .map(|i| r.get::<_, Option<String>>(i).map(Option::unwrap_or_default))
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    })
}

fn bodies_match(node: &Computer, log: &[String]) {
    for version in versions(node) {
        if matches!(version.content(), Content::Body { .. }) {
            assert_eq!(
                node.rebuild(&version),
                *fields(&version),
                "the tables lost part of {}\n{}",
                version.id(),
                log.join("\n")
            );
        }
    }
}

fn scramble(seed: u64, edits: usize) -> Vec<String> {
    let mut rt = SimTime::seed(seed);
    let mut nodes = ["a", "b", "c"].map(computer);
    // Each clock is wrong by up to a day, in either direction.
    let skew = [(); 3].map(|()| pick(&mut rt, 172_800_000) as i64 - 86_400_000);
    let mut made = 0;
    let mut log = Vec::new();
    for _ in 0..edits {
        let i = pick(&mut rt, 3);
        let done = act(&nodes[i], &mut rt, &mut made);
        log.push(format!("{i} {done}"));
        nodes[i].sql(&format!(
            "UPDATE shared_changes SET noted_at = noted_at + {}",
            if pick(&mut rt, 2) == 0 { skew[i] } else { 0 }
        ));
        if pick(&mut rt, 2) == 0 {
            let (from, to) = (pick(&mut rt, 3), pick(&mut rt, 3));
            let mail = versions(&nodes[from])
                .into_iter()
                .filter(|_| pick(&mut rt, 3) != 0)
                .collect::<Vec<_>>();
            log.push(format!(
                "{from} -> {to}: {}",
                mail.iter().map(Version::id).collect::<Vec<_>>().join(" ")
            ));
            nodes[to].store.set_batch_rows(1 + pick(&mut rt, 4));
            versions(&nodes[to]);
            nodes[to].merge(mail);
        }
    }
    for _ in 0..2 {
        for from in 0..3 {
            let mail = versions(&nodes[from]);
            for to in (0..3).filter(|to| *to != from) {
                versions(&nodes[to]);
                nodes[to].merge(mail.clone());
            }
        }
    }
    let agreed = versions(&nodes[0]);
    let mut fresh = computer("fresh");
    fresh.merge(agreed.clone());
    let shown = visible(&fresh);
    for (name, node) in ["a", "b", "c", "fresh"]
        .into_iter()
        .zip(nodes.iter().chain([&fresh]))
    {
        assert_eq!(
            versions(node),
            agreed,
            "seed {seed} {name}\n{}",
            log.join("\n")
        );
        bodies_match(node, &log);
        assert_eq!(
            visible(node),
            shown,
            "seed {seed} {name}\n{}",
            log.join("\n")
        );
    }
    log
}

#[test]
fn concurrent_real_edits_show_the_same_tables_everywhere() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |value| value.parse::<u64>().expect(name))
    };
    let (first, runs) = (number("MC_TABLES_SEED", 0), number("MC_TABLES_RUNS", 120));
    let done = std::sync::Mutex::new(BTreeMap::<String, usize>::new());
    std::thread::scope(|scope| {
        for lane in 0..8 {
            let done = &done;
            scope.spawn(move || {
                for seed in 0..runs / 8 {
                    let log = scramble(first + seed * 8 + lane, 4 + (seed as usize % 5) * 6);
                    let mut done = done.lock().unwrap();
                    for entry in log.iter().filter(|entry| entry.ends_with(": true")) {
                        // The words of an edit without its row, text or lease.
                        let words = entry
                            .split_whitespace()
                            .skip(1)
                            .filter(|word| word.chars().all(char::is_alphabetic))
                            .take(2)
                            .collect::<Vec<_>>()
                            .join(" ");
                        *done.entry(words).or_default() += 1;
                    }
                }
            });
        }
    });
    let done = done.into_inner().unwrap();
    // Writers may refuse an edit. Most have to take effect, or this shows nothing.
    assert!(done.values().sum::<usize>() as u64 > runs * 6, "{done:?}");
}

#[test]
fn two_nightly_runs_that_missed_each_other_leave_one_of_a_pair() {
    let mut a = Computer::new("a");
    a.memory("one", "Deploy only on Mondays.");
    a.memory("two", "Never deploy on other days than Monday.");
    let mut b = Computer::new("b");
    b.merge([a.winner("one"), a.winner("two")]);
    // The statements the nightly tidy-up writes for "a duplicate of".
    let archive = |loser: &str, survivor: &str| {
        let id = |global: &str| format!("(SELECT id FROM memories WHERE global_id = '{global}')");
        format!(
            "UPDATE memories SET status = 'archived', superseded_by_memory_id = {1} WHERE id = {0};
             INSERT OR IGNORE INTO memory_successor_links(source_id, successor_id, decision_key) VALUES ({0}, {1}, 'k');",
            id(loser),
            id(survivor)
        )
    };
    a.night(&archive("one", "two"), 5);
    b.night(&archive("two", "one"), 6);
    let (from_a, from_b) = (versions(&a), versions(&b));
    a.merge(from_b);
    b.merge(from_a);
    for node in [&a, &b] {
        assert_eq!(
            node.value::<String>(
                "SELECT group_concat(global_id) FROM memories WHERE status = 'active'"
            ),
            "one"
        );
    }
}
