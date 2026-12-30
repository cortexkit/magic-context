use crate::memory_writes::person::{edit, entry, set_status, undo, Edit, OwnerRef, Status, Target};

use super::*;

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
