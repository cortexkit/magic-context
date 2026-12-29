use rusqlite::{params, Connection};

use super::dreams;
use crate::{context_db::ContextDb, docs_proposals, dreamer::tasks::keeper::daily_list};

const NOW: i64 = 1_798_286_430_000;

#[test]
fn the_reminder_floor_takes_the_later_of_first_start_and_the_previous_counter_plus_one() {
    let first_start = NOW as u64;
    for (previous, expected) in [
        (Some(first_start + 10), first_start + 11),
        (Some(7), first_start),
        (None, first_start),
    ] {
        let db = ContextDb::in_memory_lab().unwrap();
        assert_eq!(
            dreams::take_over(&db, "restore:run:floor", NOW, || previous).unwrap(),
            (true, expected),
            "previous counter: {previous:?}"
        );
    }
}

fn proposal(conn: &Connection, project: &str, when: i64) {
    conn.execute(
        "INSERT INTO docs_proposals(project,created_at,checkout,base_commit,changes_json,
           dropped_json,status,status_at,body)
         VALUES (?1,?2,'/test','base','[]','[]','pending',?2,'{}')",
        params![project, when],
    )
    .unwrap();
}

fn list(conn: &Connection, project: &str, date: &str) {
    conn.execute(
        "INSERT INTO keeper_daily_lists(project_id,list_date,sealed,body,body_digest,publication_state)
         VALUES (?1,?2,1,'{}','digest','pending')",
        params![project, date],
    ).unwrap();
}

#[test]
fn restored_notices_wait_for_the_night_but_new_notices_do_not() {
    for runs_at_night in [true, false] {
        let db = ContextDb::in_memory_lab().unwrap();
        let next = crate::dreamer::cron::next_due("0 * * * *", NOW).unwrap();
        db.with_connection(|conn| {
            if runs_at_night {
                conn.execute_batch(
                    "INSERT INTO dream_schedules(level,owner_id,task,schedule,next_due_at)
                    VALUES ('project','p','nightly','0 * * * *',1);",
                )
                .unwrap();
            }
            proposal(conn, "old-docs", NOW - 1);
            list(conn, "old-list", "2026-01-01");
        });
        assert!(
            dreams::take_over(&db, "restore:run:test", NOW, || None)
                .unwrap()
                .0
        );
        db.with_connection(|conn| {
            proposal(conn, "new-docs", NOW + 1);
            list(conn, "new-list", "2027-01-01");
            let today: String = conn
                .query_row(
                    "SELECT date(?1 / 1000, 'unixepoch','localtime')",
                    [NOW],
                    |row| row.get(0),
                )
                .unwrap();
            list(conn, "today-list", &today);
            assert!(docs_proposals::pending_of(conn, "old-docs")
                .unwrap()
                .is_some());
            assert!(daily_list::by_key(conn, "old-list:2026-01-01")
                .unwrap()
                .is_some());

            let docs = docs_proposals::unpublished(conn, 10, next - 1).unwrap();
            assert_eq!(
                docs.iter()
                    .map(|one| one.project.as_str())
                    .collect::<Vec<_>>(),
                ["new-docs"]
            );
            docs_proposals::mark_published(conn, &docs[0], next - 1).unwrap();
            let lists = daily_list::unpublished(conn, 10, next - 1).unwrap();
            assert_eq!(
                lists
                    .iter()
                    .map(|one| one.project.as_str())
                    .collect::<Vec<_>>(),
                ["new-list"]
            );
            daily_list::mark_published(conn, &lists[0]).unwrap();

            let docs = docs_proposals::unpublished(conn, 10, next).unwrap();
            let lists = daily_list::unpublished(conn, 10, next).unwrap();
            if runs_at_night {
                assert_eq!(
                    docs.iter()
                        .map(|one| one.project.as_str())
                        .collect::<Vec<_>>(),
                    ["old-docs"]
                );
                assert_eq!(
                    lists
                        .iter()
                        .map(|one| one.project.as_str())
                        .collect::<Vec<_>>(),
                    ["old-list", "today-list"]
                );
                docs_proposals::mark_published(conn, &docs[0], next).unwrap();
                for list in lists {
                    daily_list::mark_published(conn, &list).unwrap();
                }
            } else {
                assert!(docs.is_empty());
                assert!(lists.is_empty());
            }
            assert!(docs_proposals::unpublished(conn, 10, next + 86_400_000)
                .unwrap()
                .is_empty());
            assert!(daily_list::unpublished(conn, 10, next + 86_400_000)
                .unwrap()
                .is_empty());
        });
    }
}
