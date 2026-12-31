use std::{cell::OnceCell, fs};

use mc_share::{
    test_support::{FakeHub, Keys, SimTime},
    Activity, Engine, Runtime,
};
use rusqlite::OptionalExtension;

use crate::memory_writes::{
    person::{self, Edit, OwnerRef, Target},
    Writer,
};

use super::*;

fn copy_db(dir: &tempfile::TempDir) -> tempfile::TempDir {
    let saved = tempfile::tempdir().unwrap();
    for name in ["mc.db", "mc.db-wal", "mc.db-shm"] {
        let path = dir.path().join(name);
        if path.exists() {
            fs::copy(path, saved.path().join(name)).unwrap();
        }
    }
    saved
}

fn opened(dir: tempfile::TempDir, name: &str) -> Computer {
    let db = Arc::new(ContextDb::open(&dir.path().join("mc.db")).unwrap());
    // The test stops SQLite connections, not the machine. Leave all WAL
    // semantics in use without forcing each sample page through the disk.
    db.with_connection(|conn| conn.execute_batch("PRAGMA synchronous=OFF").unwrap());
    Computer {
        store: store(db.clone(), name),
        db,
        dir,
    }
}

pub(super) fn computer(name: &str) -> Computer {
    thread_local! { static TEMPLATE: OnceCell<tempfile::TempDir> = const { OnceCell::new() }; }
    TEMPLATE.with(|template| {
        let template = template.get_or_init(|| {
            let Computer { store, db, dir } = Computer::new(name);
            drop(store);
            drop(db);
            dir
        });
        opened(copy_db(template), name)
    })
}

fn targets(node: &Computer, global: &str) -> Option<Target> {
    node.db.with_connection(|conn| {
        conn.query_row(
            "SELECT id, revision FROM memories WHERE global_id = ?1",
            [global],
            |r| {
                Ok(Target {
                    id: r.get(0)?,
                    revision: r.get(1)?,
                })
            },
        )
        .optional()
        .unwrap()
    })
}

fn tick(
    index: usize,
    nodes: &mut [Computer],
    engines: &mut [Engine],
    hub: &mut FakeHub,
    keys: &Keys,
    rt: &mut SimTime,
) -> Activity {
    nodes[index]
        .store
        .set_batch_rows(1 + (rt.random() % 4) as usize);
    nodes[index].store.settle_local(200).unwrap();
    let mut step = std::pin::pin!(engines[index].step(hub, &mut nodes[index].store, keys, rt));
    match std::future::Future::poll(
        step.as_mut(),
        &mut std::task::Context::from_waker(std::task::Waker::noop()),
    ) {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => panic!("the in-memory hub yielded"),
    }
}

fn rest(
    nodes: &mut [Computer],
    engines: &mut [Engine],
    hub: &mut FakeHub,
    keys: &Keys,
    rt: &mut SimTime,
) {
    for _ in 0..200 {
        let mut idle = true;
        for i in 0..nodes.len() {
            let activity = tick(i, nodes, engines, hub, keys, rt);
            idle &= !matches!(activity, Activity::Progress | Activity::Retry);
        }
        if idle
            && nodes
                .iter_mut()
                .all(|node| !node.store.has_pending().unwrap())
        {
            return;
        }
    }
    panic!("the fleet didn't come to rest");
}

fn local_writer() -> Writer<'static> {
    Writer {
        harness: "oc2",
        session: "session",
        project: "p",
        authority: None,
        line: None,
    }
}

fn agent_create(node: &Computer, text: &str) -> String {
    node.db.with_connection(|conn| {
        let write = memory_writes::save(conn, &local_writer(), "ARCHITECTURE", text).unwrap();
        assert!(write.applied);
        conn.query_row(
            "SELECT global_id FROM memories WHERE id = ?1",
            [write.memory_id.unwrap()],
            |r| r.get(0),
        )
        .unwrap()
    })
}

fn mutate(
    node: &Computer,
    ids: &[&str],
    operation: memory_writes::Operation,
    content: Option<&str>,
) {
    let rows = ids
        .iter()
        .map(|id| {
            let Target { id, revision } = targets(node, id).unwrap();
            (id, revision)
        })
        .collect::<Vec<_>>();
    node.db.with_connection(|conn| {
        let receipt = memory_writes::mutate(
            conn,
            &local_writer(),
            &memory_writes::Change {
                operation,
                targets: &rows,
                content,
                category: None,
                reason: Some("consolidate related project facts"),
            },
        )
        .unwrap();
        assert!(receipt.applied);
    });
}

fn projected(node: &Computer) -> std::collections::BTreeMap<String, Map<String, Value>> {
    node.db.with_connection(|conn| {
        let mut all = std::collections::BTreeMap::new();
        for table in TABLES {
            let mut query = conn
                .prepare(&format!(
                    "SELECT global_id, id FROM {} ORDER BY global_id",
                    table.name
                ))
                .unwrap();
            for row in query
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .unwrap()
            {
                let (global, local) = row.unwrap();
                let row = records::get_row(conn, &global).unwrap();
                let version = row.winner().unwrap();
                let built = build_body(conn, table.kind, local, Some(version))
                    .unwrap()
                    .unwrap();
                assert_eq!(&built, fields(version), "body of {global}");
                all.insert(global, built);
            }
        }
        all
    })
}

fn run(seed: u64) {
    let mut rt = SimTime::seed(seed);
    let count = 2 + (rt.random() % 3) as usize;
    let names = (0..count)
        .map(|i| format!("computer-{i}"))
        .collect::<Vec<_>>();
    let mut nodes = names.iter().map(|name| computer(name)).collect::<Vec<_>>();
    let mut engines = names
        .iter()
        .map(|name| Engine::new(name.clone()))
        .collect::<Vec<_>>();
    let mut hub = FakeHub::new(seed + 1, 8 << 20, 128 << 20);
    let keys = Keys::new([1]);
    let first = agent_create(&nodes[0], "Build the workspace before proposing deploys.");
    let second = agent_create(&nodes[0], "Every deployment needs an approved reviewer.");
    let third = agent_create(
        &nodes[0],
        "Record a link to the approval before starting a deployment.",
    );
    rest(&mut nodes, &mut engines, &mut hub, &keys, &mut rt);
    let selected = (rt.random() % count as u128) as usize;
    let offline = (selected + 1) % count;
    let copy = copy_db(&nodes[offline].dir);
    let owner = OwnerRef {
        level: "project".into(),
        owner_id: "p".into(),
    };
    let target = targets(&nodes[selected], &first).unwrap();
    let text = format!("Deploy the workspace only after approval from the release owner ({seed}).");
    nodes[selected].db.with_connection(|conn| {
        person::edit(
            conn,
            &owner,
            target,
            &Edit {
                content: Some(text.clone()),
                ..Edit::default()
            },
        )
        .unwrap();
    });
    let stale = (selected + 1) % count;
    let sql = format!("UPDATE memories SET importance = 65 WHERE global_id = '{first}'");
    nodes[stale].night(&sql, 42);
    if seed.is_multiple_of(2) {
        // Stop with the edit committed but its note not yet settled.
        let saved = copy_db(&nodes[selected].dir);
        nodes[selected] = opened(saved, &names[selected]);
        engines[selected] = Engine::new(names[selected].clone());
    } else {
        // Stop after a commit, and restore an earlier copy on another peer.
        tick(selected, &mut nodes, &mut engines, &mut hub, &keys, &mut rt);
        nodes[offline] = opened(copy, &names[offline]);
        engines[offline] = Engine::new(names[offline].clone());
    }
    rest(&mut nodes, &mut engines, &mut hub, &keys, &mut rt);
    let reference = projected(&nodes[selected]);
    assert_eq!(reference[&first]["content"], text);
    for node in &nodes {
        assert_eq!(projected(node), reference);
    }
    let i = (rt.random() % count as u128) as usize;
    match rt.random() % 3 {
        0 => mutate(
            &nodes[i],
            &[&second],
            memory_writes::Operation::Update,
            Some("Every rollout must have a reviewer."),
        ),
        1 => mutate(
            &nodes[i],
            &[&second],
            memory_writes::Operation::Archive,
            None,
        ),
        _ => mutate(
            &nodes[i],
            &[&second, &third],
            memory_writes::Operation::Merge,
            Some("Deploy the workspace only with an approved reviewer."),
        ),
    }
    rest(&mut nodes, &mut engines, &mut hub, &keys, &mut rt);
    let reference = projected(&nodes[i]);
    for node in &nodes {
        assert_eq!(projected(node), reference);
    }
    nodes[i].db.with_connection(|conn| {
        let id = conn
            .query_row(
                "SELECT id FROM memories WHERE global_id = ?1",
                [&first],
                |r| r.get(0),
            )
            .unwrap();
        let rows = [person::DeleteTarget::from(
            &memory_writes::get_memory(conn, id).unwrap().unwrap(),
        )];
        let approved = person::Approval::approved_by_operator_confirm(&owner, "delete", &rows);
        person::delete(conn, &owner, &rows, approved, "delete").unwrap();
    });
    rest(&mut nodes, &mut engines, &mut hub, &keys, &mut rt);
    for node in &nodes {
        assert!(targets(node, &first).is_none());
        let winner = node.winner(&first);
        assert!(winner.content().is_deleted());
        assert_eq!(node.value::<i64>("SELECT count(*) FROM memory_history h WHERE NOT EXISTS (SELECT 1 FROM memories m WHERE m.id = h.memory_id)"), 0);
    }
}

fn run_all(count: u64, lanes: u64) {
    // Each run owns its SQLite files and simulated mailbox, so the runs
    // can use several cores without relaxing the CI time budget.
    std::thread::scope(|scope| {
        for lane in 0..lanes {
            scope.spawn(move || {
                for seed in (lane..count).step_by(lanes as usize) {
                    run(seed);
                }
            });
        }
    });
}

#[test]
fn generated_real_writers_converge() {
    run_all(200, 4);
}

#[test]
#[ignore = "manual long real-table schedule"]
fn long_generated_real_writers_converge() {
    run_all(10_000, 8);
}
