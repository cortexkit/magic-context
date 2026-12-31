use crate::memory_writes::person::{edit, entry, set_status, undo, Edit, OwnerRef, Status, Target};

use super::*;

#[test]
fn restoring_a_memory_first_seen_archived_gives_back_its_permanent_status() {
    let owner = OwnerRef {
        level: "project".into(),
        owner_id: "p".into(),
    };
    let author = Computer::new("author");
    author.memory("rule", "A permanent rule.");
    author.sql("UPDATE memories SET status = 'permanent'");
    let permanent = author.winner("rule");
    let change_status = |computer: &Computer, status| {
        computer.db.with_connection(|conn| {
            let target = conn
                .query_row("SELECT id, revision FROM memories", [], |row| {
                    Ok(Target {
                        id: row.get(0)?,
                        revision: row.get(1)?,
                    })
                })
                .unwrap();
            set_status(conn, &owner, &[target], status).unwrap();
        });
    };
    change_status(&author, Status::Archive);
    let archived = author.winner("rule");
    assert_eq!(fields(&archived)["status_before_archive"], "permanent");

    let mut existing_peer = Computer::new("existing-peer");
    existing_peer.merge([permanent]);
    existing_peer.merge([archived.clone()]);
    change_status(&existing_peer, Status::Restore);
    assert_eq!(fields(&existing_peer.winner("rule"))["status"], "permanent");

    let mut new_peer = Computer::new("new-peer");
    new_peer.merge([archived]);
    change_status(&new_peer, Status::Restore);
    assert_eq!(fields(&new_peer.winner("rule"))["status"], "permanent");
}

#[test]
fn a_persons_undo_of_an_edit_or_archive_projects_one_history_entry_per_winner() {
    let owner = OwnerRef {
        level: "project".into(),
        owner_id: "p".into(),
    };
    for (archive, field, changed) in [
        (false, "content", "edited rule"),
        (true, "status", "archived"),
    ] {
        let a = Computer::new("author");
        let id = a.memory("memory", "original rule");
        let other = a.memory("target", "other rule");
        a.sql(&format!(
            "UPDATE memories SET overrides_memory_id = {other} WHERE id = {id}"
        ));
        let initial = a.winner("memory");
        let mut b = Computer::new("peer");
        b.merge([a.winner("target"), initial.clone()]);
        let target = |conn: &Connection| {
            conn.query_row("SELECT revision FROM memories WHERE id = ?1", [id], |r| {
                Ok(Target {
                    id,
                    revision: r.get(0)?,
                })
            })
            .unwrap()
        };
        a.db.with_connection(|conn| {
            if archive {
                set_status(conn, &owner, &[target(conn)], Status::Archive).unwrap();
            } else {
                edit(
                    conn,
                    &owner,
                    target(conn),
                    &Edit {
                        content: Some(changed.into()),
                        ..Edit::default()
                    },
                )
                .unwrap();
            }
        });
        let middle = a.winner("memory");
        assert!(middle.rank().person > initial.rank().person);
        assert_eq!(fields(&middle)[field], changed);
        b.merge([middle.clone()]);
        assert_eq!(fields(&middle)["person_edited"], true);
        assert!(b.value::<bool>(&format!(
            "SELECT {} FROM memories m WHERE m.global_id = 'memory'",
            crate::keeper_protect::PERSON_EDIT
        )));
        a.db.with_connection(|conn| {
            let target = target(conn);
            let saved = entry(conn, target.id, target.revision).unwrap().unwrap();
            undo(conn, &owner, target, &saved).unwrap();
        });
        let final_version = a.winner("memory");
        assert!(final_version.rank().person > middle.rank().person);
        assert_eq!(fields(&final_version)[field], fields(&initial)[field]);
        assert_eq!(fields(&final_version)["overrides_memory_id"], "target");
        b.merge([final_version.clone()]);
        b.merge([middle, final_version.clone()]);
        assert_eq!(b.rebuild(&final_version), *fields(&final_version));
        b.db.with_connection(|conn| {
            let rows = conn
                .prepare(
                    "SELECT decision_key, before_json, after_json FROM memory_history ORDER BY id",
                )
                .unwrap()
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_ne!(rows[0].0, rows[1].0);
            let original = &fields(&initial)[field];
            for ((key, before, after), (from, to)) in rows.into_iter().zip([
                (original.clone(), json!(changed)),
                (json!(changed), original.clone()),
            ]) {
                assert!(key.starts_with("shared:memory@"));
                assert_eq!(
                    serde_json::from_str::<Value>(&before).unwrap()["snapshot"][field],
                    from
                );
                assert_eq!(
                    serde_json::from_str::<Value>(&after).unwrap()["snapshot"][field],
                    to
                );
            }
        });
    }
}

#[test]
fn a_local_write_under_a_deleted_id_reappears_only_under_a_fresh_id() {
    let mut a = Computer::new("a");
    let mut b = Computer::new("b");
    a.memory("stale", "old fact");
    b.merge([a.winner("stale")]);
    let deleted = Version::deleted("stale".into());
    a.merge([deleted.clone()]);
    b.merge([deleted.clone()]);

    let local = b.memory("stale", "rewritten fact");
    person_importance(&b, 44);
    assert_eq!(b.winner("stale"), deleted);
    let fresh: String = b.db.with_connection(|conn| {
        conn.query_row(
            "SELECT global_id FROM memories WHERE id = ?1",
            [local],
            |r| r.get(0),
        )
        .unwrap()
    });
    assert_ne!(fresh, "stale");
    let rewritten = b.winner(&fresh);
    assert_eq!(fields(&rewritten)["content"], "rewritten fact");
    assert_eq!(fields(&rewritten)["importance"], 44);
    a.merge([rewritten.clone()]);
    assert_eq!(a.winner("stale"), deleted);
    assert_eq!(a.rebuild(&rewritten), *fields(&rewritten));
}

#[test]
fn permanent_local_delete_does_not_version_referencing_rows() {
    use memory_writes::person::{purge_approved, ReviewedDelete};

    let a = Computer::new("a");
    let target = a.memory("target", "old fact");
    a.memory("referrer", "still a fact");
    a.sql(&format!(
        "UPDATE memories SET overrides_memory_id = {target} WHERE global_id = 'referrer'"
    ));
    let initial = a.winner("referrer");
    let mut b = Computer::new("b");
    b.merge([a.winner("target"), initial.clone()]);
    a.db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        purge_approved(&tx, ReviewedDelete::from_approved_review("p", &[target])).unwrap();
        tx.commit().unwrap();
    });
    assert_eq!(
        a.value::<i64>("SELECT count(*) FROM shared_changes WHERE global_id = 'referrer'"),
        0
    );
    let deletion = a.winner("target");
    assert!(deletion.content().is_deleted());
    assert_eq!(a.winner("referrer"), initial);
    b.merge([deletion]);
    for node in [&a, &b] {
        assert_eq!(
            node.value::<Option<i64>>(
                "SELECT overrides_memory_id FROM memories WHERE global_id = 'referrer'"
            ),
            None
        );
        assert_eq!(node.winner("referrer"), initial);
        assert_eq!(node.rebuild(&initial), *fields(&initial));
    }
}

#[test]
fn a_promoted_or_dismissed_observation_stays_consumed_after_a_stale_automatic_arrival() {
    use memory_writes::person::{dismiss_observations, pending_observations, promote};

    for promote_it in [false, true] {
        let mut a = Computer::new("a");
        a.sql(
            "INSERT INTO memory_observations (global_id, content, session_id, created_at)
               VALUES ('observation', 'Likes tea.', 's1', 1)",
        );
        let original = a.winner("observation");
        let mut b = Computer::new("b");
        b.merge([original.clone()]);
        let id = a.value::<i64>("SELECT id FROM memory_observations");
        let before = a.value::<i64>("SELECT revision FROM memory_observations");
        let new_id = a.db.with_connection(|conn| {
            if promote_it {
                let memory = promote(conn, id, ("mc:user-unsorted", "USER_MEMORY")).unwrap();
                Some(
                    conn.query_row(
                        "SELECT global_id FROM memories WHERE id = ?1",
                        [memory],
                        |r| r.get::<_, String>(0),
                    )
                    .unwrap(),
                )
            } else {
                assert_eq!(dismiss_observations(conn, &[id]).unwrap(), 1);
                None
            }
        });
        assert!(a.value::<i64>("SELECT revision FROM memory_observations") >> 16 > before >> 16);
        let consumed = a.winner("observation");
        assert!(consumed.rank().person > original.rank().person);
        let stale = edited(&original, |f| {
            f.insert("content".into(), json!("Likes rain."));
        });
        b.merge([stale.clone()]);
        a.merge([stale]);
        b.merge([consumed.clone()]);
        if let Some(new_id) = &new_id {
            let memory = a.winner(new_id);
            b.merge([memory.clone()]);
            assert_eq!(b.rebuild(&memory), *fields(&memory));
        }
        for node in [&a, &b] {
            assert_eq!(node.winner("observation"), consumed);
            node.db.with_connection(|conn| {
                let id = conn
                    .query_row("SELECT id FROM memory_observations", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap();
                assert!(pending_observations(conn, &[id]).unwrap().is_empty());
            });
        }
    }
}
