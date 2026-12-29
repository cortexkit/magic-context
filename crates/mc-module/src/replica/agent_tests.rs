use rusqlite::{params, Connection};
use serde_json::json;

use super::hub::InMemoryHub;
use super::seal::{SealInput, Sealer};
use super::test_support::{memory, Computer, TestSealer, KEY};
use super::wire::{self, Body, Envelope, Writer};

const AGENT: &str = "agent_0000000000000002";
const SUBJECT: &str = "ck.fleet.memory.agent.agent_0000000000000002";

fn own_memory(conn: &Connection, agent: &str, content: &str) -> i64 {
    conn.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content,
             normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES ('agent', ?1, 'swe:architecture', 'ARCHITECTURE', ?2, ?3, 1, 1, 1, 1)",
        params![
            agent,
            content,
            crate::memory_writes::normalized_hash(content)
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[tokio::test]
async fn late_private_memory_of_a_retired_agent_is_deleted_on_both_computers() {
    use crate::retire::delete::{delete_session, Target};
    let hub = InMemoryHub::new();
    let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    a.sync().await;
    b.sync().await;
    a.db.with_connection(|db| {
        own_memory(db, AGENT, "Visible first");
    });
    a.sync().await;
    b.sync().await;
    a.db.with_connection(|db| {
        own_memory(db, AGENT, "Already sent, read later");
        let project = own_memory(db, AGENT, "Project fact");
        db.execute("UPDATE memories SET level='project', owner_id='pj-a', source_session_id='ses_old' WHERE id=?1", [project]).unwrap();
        let workspace = own_memory(db, AGENT, "Workspace fact");
        db.execute("UPDATE memories SET level='workspace', owner_id='ws-a', source_session_id='ses_old' WHERE id=?1", [workspace]).unwrap();
    });
    a.sync().await;
    assert_eq!(b.live(), ["Visible first"]);
    b.db.with_connection(|db| {
        db.execute("INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES ('ses_old',?1,'deleting',1)",[AGENT]).unwrap();
        delete_session(db, Target{agent: AGENT,session:"ses_old"}).unwrap();
        crate::retire::rows::finish_delete(db,"ses_old",2).unwrap();
    });
    assert!(b.live().is_empty());
    b.sync().await;
    assert_eq!(b.live(), ["Project fact", "Workspace fact"]);
    b.sync().await;
    a.sync().await;
    assert_eq!(a.live(), ["Project fact", "Workspace fact"]);
}

#[tokio::test]
async fn deleting_and_parked_owners_reject_late_memories_but_left_stored_does_not() {
    for (state, reason, closed) in [
        ("deleting", None, true),
        ("parked", None, true),
        ("left_stored", Some("held_by_another"), false),
    ] {
        let hub = InMemoryHub::new();
        let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
        a.db.with_connection(|db| {
            own_memory(db, AGENT, "Private late memory");
        });
        a.sync().await;
        b.db.with_connection(|db| {
            db.execute(
                "INSERT INTO retire_chats(session,agent_id,state,reason,state_at)
              VALUES ('unrelated-chat-id',?1,?2,?3,1)",
                params![AGENT, state, reason],
            )
            .unwrap();
        });
        b.follow_all().await;
        assert_eq!(b.live().is_empty(), closed, "receiver in {state}");
        assert_eq!(
            b.value::<i64>("SELECT count(*) FROM replica_outbox WHERE change = 'delete'"),
            i64::from(closed)
        );
        b.sync().await;
        a.sync().await;
        assert_eq!(a.live().is_empty(), closed, "sender after {state}");
    }
}

#[test]
fn agent_write_and_child_changes_are_captured() {
    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    let id =
        a.db.with_connection(|conn| own_memory(conn, AGENT, "Own fact."));
    assert_eq!(a.texts("SELECT change FROM replica_outbox"), ["create"]);
    // A row that already went out gets a new revision for a child change.
    a.execute(&format!(
        "UPDATE memories SET global_id = 'store.m1' WHERE id = {id};
         UPDATE replica_outbox SET state = 'published';
         INSERT INTO memory_verifications (memory_id, file_path, verified_at)
             VALUES ({id}, 'src/config.rs', 1);"
    ));
    assert_eq!(a.value::<i64>("SELECT revision FROM memories"), 2);
    assert_eq!(
        a.texts("SELECT change FROM replica_outbox WHERE state = 'pending'"),
        ["metadata"]
    );
}

#[tokio::test]
async fn agent_memories_share_edits_archives_purges_and_retirement() {
    let hub = InMemoryHub::new();
    let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    a.sync().await;
    b.sync().await;
    let id =
        a.db.with_connection(|conn| own_memory(conn, AGENT, "Own fact."));
    a.sync().await;
    b.follow_all().await;
    assert_eq!(hub.messages()[0].subject, SUBJECT);
    assert_eq!(
        b.texts("SELECT level || ':' || owner_id FROM memories"),
        [format!("agent:{AGENT}")]
    );
    assert_eq!(b.live(), ["Own fact."]);

    b.execute("UPDATE memories SET content = 'Edited on the second computer.'");
    b.sync().await;
    a.follow_all().await;
    assert_eq!(a.live(), ["Edited on the second computer."]);

    a.execute("UPDATE memories SET status = 'archived'");
    a.sync().await;
    b.follow_all().await;
    assert!(b.live().is_empty());
    assert_eq!(b.texts("SELECT status FROM memories"), ["archived"]);

    a.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        crate::memory_writes::person::purge_replica_tombstone(&tx, id).unwrap();
        tx.commit().unwrap();
    });
    a.sync().await;
    b.follow_all().await;
    assert_eq!(b.value::<i64>("SELECT count(*) FROM memories"), 0);
    assert_eq!(
        b.value::<String>(
            "SELECT level || ':' || owner FROM replica_ids WHERE deleted_at IS NOT NULL"
        ),
        format!("agent:{AGENT}")
    );

    a.db.with_connection(|conn| {
        own_memory(conn, AGENT, "Retire this from both computers.");
        own_memory(
            conn,
            "agent_0000000000000003",
            "Keep this other agent's fact.",
        );
    });
    a.sync().await;
    b.follow_all().await;
    assert_eq!(b.live().len(), 2);
    b.db.with_connection(|conn| {
        let mut stmt = conn.prepare("SELECT id, global_id FROM memories").unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap();
        for row in rows {
            let (id, global) = row.unwrap();
            assert!(mc_db::keeper_protect::record_replica_edit(
                conn,
                id,
                &global,
                1,
                &super::test_support::box_of(1)
            )
            .unwrap());
        }
    });
    // Retire from the receiving side, so its recorded subject must be
    // enough to address the tombstone back to the original writer.
    b.db.with_connection(|conn| {
        use crate::retire::delete::{delete_session, Target};
        delete_session(
            conn,
            Target {
                agent: AGENT,
                session: "ses_own_chat",
            },
        )
        .unwrap();
    });
    assert_eq!(
        b.texts("SELECT project_path FROM memory_journal WHERE operation = 'replica_person_edit'"),
        ["agent_0000000000000003"]
    );
    b.sync().await;
    a.follow_all().await;
    for computer in [&a, &b] {
        assert_eq!(computer.live(), ["Keep this other agent's fact."]);
        assert_eq!(
            computer.value::<i64>(
                "SELECT count(*) FROM memories WHERE owner_id = 'agent_0000000000000002'"
            ),
            0
        );
        assert_eq!(
            computer.value::<i64>("SELECT count(*) FROM replica_rejects"),
            0
        );
    }
    assert_eq!(hub.messages().last().unwrap().subject, SUBJECT);

    // Neither stream recreation nor a late follower drops the live agent
    // row or restores a deleted one.
    let replaced_hub = InMemoryHub::named("replacement stream");
    Computer::open(&replaced_hub, 2, b.copy()).sync().await;
    let late = Computer::new(&replaced_hub, 3);
    late.sync().await;
    assert_eq!(late.live(), ["Keep this other agent's fact."]);
    assert_eq!(
        late.value::<i64>(
            "SELECT count(*) FROM replica_ids WHERE level = 'agent' AND deleted_at IS NOT NULL"
        ),
        2
    );
}

/// A producer independent of capture lets the same stream exercise the
/// receiver even when the local writer doesn't know the agent subject.
async fn send_agent_snapshot(hub: &InMemoryHub, owner: &str) {
    send_memory_snapshot(hub, SUBJECT, "agent", owner, 1).await;
}

async fn send_memory_snapshot(
    hub: &InMemoryHub,
    subject: &str,
    level: &str,
    owner: &str,
    revision: i64,
) {
    let global_id = "other-store.m1";
    let body = Body {
        kind: "memory".into(),
        global_id: global_id.into(),
        revision,
        base_revision: 0,
        change: "create".into(),
        writer: Writer {
            box_id: super::test_support::box_of(8),
            store_id: "other-store".into(),
            actor: "agent".into(),
            dreamer_epoch: None,
        },
        status_before_archive: None,
        person_edited: None,
        snapshot: json!({
            "level": level, "owner_id": owner, "category": "swe:architecture",
            "origin_category": "ARCHITECTURE", "content": "An agent's private fact.",
            "normalized_hash": "private-hash", "first_seen_at": 1, "created_at": 1,
            "updated_at": 1, "last_seen_at": 1, "status": "active"
        })
        .as_object()
        .cloned(),
    };
    let sealed = TestSealer::new(KEY, 1)
        .seal_batch(&[SealInput {
            aad: wire::aad(global_id, revision, subject),
            plaintext: zeroize::Zeroizing::new(body.to_bytes()),
        }])
        .await
        .unwrap()
        .remove(0);
    let envelope = Envelope {
        global_id: global_id.into(),
        revision,
        epoch: sealed.epoch,
        nonce: sealed.nonce,
        ciphertext: sealed.ciphertext,
    };
    let message_id = wire::message_id(global_id, revision, "other-store");
    hub.inject(subject, Some(&message_id), envelope.to_bytes());
}

#[tokio::test]
async fn a_stale_retired_agent_snapshot_cannot_delete_a_newer_workspace_memory() {
    let hub = InMemoryHub::new();
    let b = Computer::new(&hub, 2);
    b.execute(&format!(
        "INSERT INTO retire_chats(session,agent_id,state,state_at)
        VALUES ('retired-chat','{AGENT}','deleted',1)"
    ));
    let subject = wire::subject("memory", Some("workspace"), AGENT).unwrap();
    send_memory_snapshot(&hub, &subject, "workspace", AGENT, 2).await;
    b.sync().await;
    assert_eq!(b.texts("SELECT level FROM memories"), ["workspace"]);
    send_agent_snapshot(&hub, AGENT).await;
    b.sync().await;
    assert_eq!(b.texts("SELECT level FROM memories"), ["workspace"]);
    assert_eq!(
        b.value::<i64>("SELECT count(*) FROM replica_outbox WHERE change = 'delete'"),
        0
    );
}

#[tokio::test]
async fn an_agent_record_does_not_stop_a_later_project_arrival() {
    let hub = InMemoryHub::new();
    let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    send_agent_snapshot(&hub, AGENT).await;
    memory(&a, "pj-one", "A project fact after the agent record.");
    a.sync().await;
    b.follow_all().await;
    assert_eq!(b.replica.position().unwrap(), 2);
    assert_eq!(
        b.value::<i64>("SELECT count(*) FROM memories WHERE level = 'project'"),
        1
    );
    assert_eq!(
        b.value::<i64>("SELECT count(*) FROM memories WHERE level = 'agent'"),
        1
    );
    assert_eq!(b.value::<i64>("SELECT count(*) FROM replica_rejects"), 0);
}

#[tokio::test]
async fn an_agent_snapshot_cannot_arrive_under_another_agents_subject() {
    let hub = InMemoryHub::new();
    send_agent_snapshot(&hub, "agent_0000000000000003").await;
    let b = Computer::new(&hub, 2);
    b.follow_all().await;
    assert!(b.live().is_empty());
    assert!(b
        .value::<String>("SELECT reason FROM replica_rejects")
        .starts_with(&super::apply::unread(
            "the snapshot belongs on ck.fleet.memory.agent.agent_0000000000000003"
        )));
}

#[tokio::test]
async fn a_received_agent_memory_is_private_to_the_exact_agent() {
    let hub = InMemoryHub::new();
    let (a, b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    // Give a workspace the same owner text in this fixture to catch a read
    // that checks the id but forgets to check the level.
    let shared = memory(&a, "pj-one", "Visible to this workspace.");
    a.execute(&format!(
        "UPDATE memories SET level = 'workspace', owner_id = '{AGENT}' WHERE id = {shared}"
    ));
    a.sync().await;
    send_agent_snapshot(&hub, AGENT).await;
    b.follow_all().await;
    b.db.with_connection(|conn| {
        use crate::head_memories::{read_rows, read_session_rows};
        let reader = crate::memory_profile::visibility::Reader::default();
        let read = |project, agent| {
            read_session_rows(conn, project, Some(AGENT), agent, 2, &reader)
                .unwrap()
                .into_iter()
                .map(|row| row.content)
                .collect::<Vec<_>>()
        };
        let shared = "Visible to this workspace.";
        assert_eq!(read(Some("pj-one"), None), [shared]);
        assert_eq!(read(None, Some("agent_0000000000000003")), [shared]);
        assert_eq!(
            read(None, Some(AGENT)),
            [shared, "An agent's private fact."]
        );
        let workspace = read_rows(conn, None, Some(AGENT), 2).unwrap();
        assert_eq!(workspace.len(), 1);
        assert_eq!(workspace[0].content, shared);
    });
    let copy = b.copy();
    let app = crate::app_read::AppRead::new(None, Some(copy.path().join("mc.db")));
    let workspace = app
        .read(
            "memories.page",
            json!({"level": "workspace", "owner": AGENT}),
        )
        .await
        .unwrap();
    assert_eq!(workspace["memories"].as_array().unwrap().len(), 1);
    assert_eq!(
        workspace["memories"][0]["content"],
        "Visible to this workspace."
    );
    assert!(app
        .read("memories.page", json!({"level": "agent", "owner": AGENT}))
        .await
        .is_err());
}
