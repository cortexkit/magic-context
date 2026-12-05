//! Project-neutral baselines, the order of fleet aliases, and recovery of
//! a move back to a computer that joined another fleet.

use super::*;
use crate::agent_data::crash::{Mode, Plan};
use crate::legacy_projects::joins;
use crate::replica::join_history::FinishedJoin;
use crate::replica::join_status::{IdChange, Kind};

const P1: &str = "pj-00000000000000a1";
const P2: &str = "pj-00000000000000a2";
const P3: &str = "pj-00000000000000a3";
const MISMATCH: &str = "the installed session differs from its trial";
const CARRIED_WITH_PROJECT: &[&str] = &[
    "notes",
    "session_projects",
    "memory_publications",
    "memory_pending_facts",
    "memory_stage_attempts",
];

fn join(seq: i64, from: &str, to: &str) -> FinishedJoin {
    FinishedJoin {
        seq,
        hub_id: "cd".repeat(32),
        done_at_ms: 700 + seq,
        id_changes: vec![IdChange {
            kind: Kind::Project,
            old_id: from.into(),
            new_id: to.into(),
        }],
    }
}

fn seed_closed(a: &Machine, project: &str) {
    seed(&a.conn(), "s1", project);
    a.conn()
        .execute("UPDATE memory_pending_facts SET project_path=?1", [project])
        .unwrap();
}

fn projects_of_s1(conn: &Connection) -> Vec<String> {
    let mut found = Vec::new();
    for table in CARRIED_WITH_PROJECT {
        let sql = match *table {
            "memory_publications" => {
                "SELECT DISTINCT project_path FROM memory_publications WHERE source_session_id='s1'"
                    .to_owned()
            }
            "memory_pending_facts" => "SELECT DISTINCT project_path FROM memory_pending_facts WHERE publication_id='pub-s1'".to_owned(),
            other => format!("SELECT DISTINCT project_path FROM {other} WHERE session_id='s1'"),
        };
        let values: Vec<Option<String>> = conn
            .prepare(&sql)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for value in values {
            found.push(format!(
                "{table}={}",
                value.unwrap_or_else(|| "NULL".into())
            ));
        }
    }
    found
}

/// Facts about the live schema the normalization depends on: every trigger
/// on a carried table, every unique index of a carried table, and the
/// carried columns whose name suggests a project or an embedded key.
#[tokio::test]
async fn r3_probe_carried_schema() {
    let (a, _) = machines(&[]);
    let conn = a.conn();
    for table in crate::agent_data::moved::MOVED {
        let triggers: Vec<(String, String)> = conn
            .prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND tbl_name=?1")
            .unwrap()
            .query_map([table.name], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (name, sql) in triggers {
            eprintln!("TRIGGER {} {name}: {}", table.name, sql.replace('\n', " "));
        }
        let indexes: Vec<(String, i64, i64)> = conn
            .prepare("SELECT name, \"unique\", partial FROM pragma_index_list(?1)")
            .unwrap()
            .query_map([table.name], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (name, unique, partial) in indexes {
            let members: Vec<Option<String>> = conn
                .prepare("SELECT name FROM pragma_index_info(?1)")
                .unwrap()
                .query_map([&name], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            eprintln!(
                "INDEX {} {name} unique={unique} partial={partial} {:?}",
                table.name, members
            );
        }
        for column in table.carried() {
            if column.name.contains("project")
                || column.name.contains("key")
                || column.name.contains("json")
            {
                eprintln!("COLUMN {}.{}", table.name, column.name);
            }
        }
    }
}

/// Two joins in a row (P1 to P2, then P2 to P3): the closed copy follows
/// both, `diverged` stays `at_cut`, and the restore lands under P3 with the
/// trial's expected baseline equal to the installed rows.
#[tokio::test]
async fn r3_two_joins_then_restore_lands_under_the_last_id_and_matches_its_trial() {
    let (a, _) = machines(&["s1"]);
    seed_closed(&a, P1);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    let db = a.module.inner.db.as_ref().unwrap();
    joins::apply(db, &join(1, P1, P2)).unwrap();
    joins::apply(db, &join(2, P2, P3)).unwrap();
    assert!(
        projects_of_s1(&a.conn()).iter().all(|p| p.ends_with(P3)),
        "{:?}",
        projects_of_s1(&a.conn())
    );
    let aliases = joins::project_aliases(&a.conn()).unwrap();
    assert_eq!(aliases.get(P1).map(String::as_str), Some(P3));
    assert_eq!(aliases.get(P2).map(String::as_str), Some(P3));
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let (activated, log) =
        crate::test_log::logged_async(a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"]))
            .await;
    activated.unwrap();
    assert!(!log.contains(MISMATCH), "{log}");
    assert!(
        projects_of_s1(&a.conn()).iter().all(|p| p.ends_with(P3)),
        "{:?}",
        projects_of_s1(&a.conn())
    );
    assert_eq!(
        a.entry("s1").unwrap().baseline,
        Some(a.marked_fingerprint("s1"))
    );
    assert_eq!(
        a.diverged(RESTORE_AGAIN, &["s1"]).await.unwrap(),
        ["at_cut"]
    );
}

/// The same for a plain move back to the computer that moved the chat out.
#[tokio::test]
async fn r3_plain_move_back_after_two_joins_matches_its_trial() {
    let (a, b) = machines(&["s1"]);
    seed_closed(&a, P1);
    move_session(&a, &b, CUT, "machine-b").await;
    let db = a.module.inner.db.as_ref().unwrap();
    joins::apply(db, &join(1, P1, P2)).unwrap();
    joins::apply(db, &join(2, P2, P3)).unwrap();
    b.send_out(BACK, &["s1"]).await;
    assert_eq!(a.diverged(BACK, &["s1"]).await.unwrap(), ["at_cut"]);
    a.op("import", BACK, &["s1"]).await.unwrap();
    b.release(BACK, &["s1"], "machine-a").await;
    let (activated, log) = crate::test_log::logged_async(a.op("activate", BACK, &["s1"])).await;
    assert_eq!(activated.unwrap(), json!({}));
    assert!(!log.contains(MISMATCH), "{log}");
    assert!(
        projects_of_s1(&a.conn()).iter().all(|p| p.ends_with(P3)),
        "{:?}",
        projects_of_s1(&a.conn())
    );
    assert_eq!(
        a.entry("s1").unwrap().baseline,
        Some(a.marked_fingerprint("s1"))
    );
}

/// A closed chat under a `git:` project key stays `at_cut` after re-keying.
/// Restoring that file wakes the old-key worker, which in turn wakes the
/// join after assigning the rows their first `pj-` project id.
#[tokio::test]
async fn r3_legacy_migration_then_join_keeps_at_cut_and_reports_where_a_restore_lands() {
    use crate::legacy_projects::{self, golden_repository, GOLDEN_ROOT_COMMIT};
    use crate::replica::join_history::JoinHistoryReader;
    use std::time::Duration;
    struct History(FinishedJoin);
    #[async_trait::async_trait]
    impl JoinHistoryReader for History {
        async fn read(&self) -> Option<Vec<FinishedJoin>> {
            Some(vec![self.0.clone()])
        }
    }

    let (a, _) = machines(&["s1"]);
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("project");
    golden_repository(&repository);
    let old = format!("git:{GOLDEN_ROOT_COMMIT}");
    seed_closed(&a, &old);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    let db = a.module.inner.db.as_ref().unwrap();
    legacy_projects::move_legacy_project_for_test(db, &old, P1);
    let history = History(join(1, P1, P2));
    joins::apply(db, &history.0).unwrap();
    assert!(db.legacy_project_keys().unwrap().is_empty());
    *a.shared.registry.lock().unwrap() = Some(json!({"result": {
        "workspaces": [], "generation": 1, "incarnation": "registry-1",
        "projects": [{"projectId": P1, "name": "fixture", "implicit": false,
            "refKind": "local", "roots": [repository], "rootRecords": [{
                "root": repository, "remotes": [], "incarnation": null,
                "registrationEpoch": null, "identity": "bound",
                "approval": {"state": "approved", "journalSeq": null}
            }]}]
    }}));
    let capture = crate::test_log::capture();
    let wake = a.module.legacy_wake().clone();
    let worker = tokio::spawn({
        let (client, db, wake) = (Mover(a.shared.clone()), db.clone(), wake.clone());
        async move { legacy_projects::run_for_installs(&client, db, wake).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while capture.count("no legacy project rows are left") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the worker is idle before the restore");
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let (activated, log) =
        crate::test_log::logged_async(a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"]))
            .await;
    activated.unwrap();
    assert!(!log.contains(MISMATCH), "{log}");
    assert_project(&a, &old, "the id in the file");
    let started = tokio::time::Instant::now();
    // The real join task waits on this same notification or its backstop.
    // Run its next round only after the old-key worker sends that wake.
    assert!(wake.join_woke(Duration::from_secs(5)).await);
    assert_project(&a, P1, "after the old-key worker");
    assert!(joins::round(&history, db).await);
    assert_project(&a, P2, "after the join wake");
    assert!(started.elapsed() < Duration::from_secs(3600));
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert_eq!(
        a.entry("s1").unwrap().baseline,
        Some(a.marked_fingerprint("s1"))
    );
}

/// A file carries an id, not a join sequence. Installation applies the
/// final composition once, not the current aliases as a chain.
/// Reuse: P1 joins as P2, then a different local project P3 is renamed to
/// P1. Rejoin: P1 to P2, then P2 back to P1.
#[tokio::test]
async fn r3_alias_map_against_seq_order() {
    let reuse = join(2, P3, P1);
    let rejoin = join(2, P2, P1);
    for (last, when, file_id, expected) in [
        (&reuse, "before either join", P1, P2),
        (&reuse, "before either join", P3, P1),
        (&reuse, "between joins", P2, P2),
        (&reuse, "between joins", P3, P1),
        (&reuse, "after both joins", P1, P2),
        (&reuse, "after both joins", P2, P2),
        (&rejoin, "before or after the rejoin", P1, P1),
        (&rejoin, "between joins", P2, P1),
    ] {
        let (source, receiver) = machines(&["s1"]);
        let db = receiver.module.inner.db.as_ref().unwrap();
        joins::apply(db, &join(1, P1, P2)).unwrap();
        joins::apply(db, last).unwrap();
        assert!(joins::applied(&receiver.conn(), last).unwrap());
        let aliases = joins::project_aliases(&receiver.conn()).unwrap();
        if last == &rejoin {
            assert_eq!(
                aliases,
                std::collections::HashMap::from([(P2.to_owned(), P1.to_owned())])
            );
        } else {
            assert_eq!(
                aliases,
                std::collections::HashMap::from([
                    (P1.to_owned(), P2.to_owned()),
                    (P3.to_owned(), P1.to_owned())
                ])
            );
        }
        seed_closed(&source, file_id);
        source.archive(ARCHIVED, &["s1"]).await;
        restore_file(&source.shared, ARCHIVED, RESTORE, "s1");
        receiver
            .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        receiver
            .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        assert_project(&receiver, expected, when);
    }
}

fn assert_project(machine: &Machine, project: &str, description: &str) {
    let expected: Vec<_> = CARRIED_WITH_PROJECT
        .iter()
        .map(|table| format!("{table}={project}"))
        .collect();
    assert_eq!(projects_of_s1(&machine.conn()), expected, "{description}");
}

/// A recorded join that no longer decodes makes every install refuse, a
/// plain first move included; the base build never read join records at
/// install.
#[tokio::test]
async fn r3_an_unreadable_join_record_refuses_a_plain_move() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", P1);
    b.conn()
        .execute(
            "INSERT INTO context_store_meta(key, value) VALUES ('hub_join_applied_seq:0000000000000000009/x/1', 'not json')",
            [],
        )
        .unwrap();
    a.send_out(CUT, &["s1"]).await;
    // diverged reads the alias map for its collision count.
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["unknown"]);
    let refusal = b.op("import", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refusal), "unavailable");
    assert!(
        refusal
            .message
            .contains("this computer's record of fleet joins cannot be read"),
        "{refusal:?}"
    );
    assert!(!refusal.message.contains("Conversion error"), "{refusal:?}");
}

#[tokio::test]
async fn a_null_project_value_is_also_neutral_in_a_marked_baseline() {
    let (a, _) = machines(&["s1"]);
    seed_closed(&a, P1);
    a.conn()
        .execute(
            "UPDATE notes SET project_path=NULL WHERE session_id='s1'",
            [],
        )
        .unwrap();
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.conn()
        .execute(
            "UPDATE notes SET project_path=?1 WHERE session_id='s1'",
            [P2],
        )
        .unwrap();
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
}

#[tokio::test]
async fn a_recovered_activation_with_a_legacy_key_wakes_the_mover() {
    let (a, b) = machines(&["s1"]);
    seed_closed(&a, PROJECT);
    a.send_out(CUT, &["s1"]).await;
    b.op("import", CUT, &["s1"]).await.unwrap();
    a.release(CUT, &["s1"], "machine-b").await;
    let crash = Plan::at("activate installing", 0, Mode::Crash);
    assert!(stopped_at(&crash, b.op("activate", CUT, &["s1"]))
        .await
        .is_none());
    let b = reboot_machine(b, true).await;
    assert_eq!(b.status(CUT).await, "activated");
    assert_project(&b, PROJECT, "recovered plain move");
    assert!(
        b.module
            .legacy_wake()
            .install_woke(std::time::Duration::from_millis(20))
            .await
    );
}

#[tokio::test]
async fn missing_carried_store_column_is_incompatible_version_on_import() {
    let (a, b) = machines(&["s1"]);
    seed_closed(&a, P1);
    a.send_out(CUT, &["s1"]).await;
    b.conn()
        .execute_batch("ALTER TABLE notes DROP COLUMN anchor_block_id;")
        .unwrap();
    let error = b.op("import", CUT, &["s1"]).await.unwrap_err();
    assert_eq!(code(&error), "incompatible_version", "{error:?}");
    assert!(
        error
            .message
            .contains("notes.anchor_block_id does not exist in this store"),
        "{error:?}"
    );
    assert_eq!(b.status(CUT).await, "none");
    assert!(!source::cut_folder(&b.db, CUT).exists());
}

/// Normalization ignores changes to project ids even without a join. It
/// also ignores the project slot of the canonical JSON summary-attempt
/// key, but compares a noncanonical spelling byte for byte.
#[tokio::test]
async fn r3_project_values_changed_outside_a_join_are_hidden() {
    let (a, _) = machines(&["s1"]);
    seed_closed(&a, P1);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    let conn = a.conn();
    // No join is recorded: the note now names an unrelated project.
    conn.execute(
        "UPDATE notes SET project_path=?1 WHERE session_id='s1'",
        [P3],
    )
    .unwrap();
    conn.execute(
        "UPDATE session_projects SET project_path=?1 WHERE session_id='s1'",
        [P2],
    )
    .unwrap();
    assert!(joins::project_aliases(&conn).unwrap().is_empty());
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    let key: String = conn
        .query_row("SELECT stage_key FROM memory_stage_attempts", [], |r| {
            r.get(0)
        })
        .unwrap();
    let spaced = key.replace(',', ", ");
    conn.execute("UPDATE memory_stage_attempts SET stage_key=?1", [&spaced])
        .unwrap();
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["advanced"]);
}

/// Text and integers at the edges of JSON survive export's re-parse: the
/// baseline written at export equals the local fingerprint.
#[tokio::test]
async fn r3_export_baseline_matches_local_rows_with_edge_values() {
    let (a, _) = machines(&["s1"]);
    seed_closed(&a, P1);
    a.conn()
        .execute(
            "UPDATE notes SET content=?1, created_at=?2, updated_at=?3 WHERE session_id='s1'",
            params![
                "a\u{2028}b\u{7f}\u{1}\u{1F600}\"\\\u{FEFF}é\u{0301}",
                9_007_199_254_740_991_i64,
                -9_007_199_254_740_991_i64
            ],
        )
        .unwrap();
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    assert_eq!(
        a.entry("s1").unwrap().baseline,
        Some(a.marked_fingerprint("s1"))
    );
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
}

/// A join can record its applied mark while another task holds the journal
/// lock. An unreadable journal also cannot prevent it re-keying a closed
/// chat's rows and its project records.
#[tokio::test]
async fn r3_a_join_does_not_wait_for_or_read_the_move_journal() {
    let (a, _) = machines(&["s1"]);
    seed_closed(&a, P1);
    a.conn().execute_batch(&format!(
        "INSERT INTO primer_candidates(project_path,harness,session_id,question,normalized_question,source_message_time,created_at)
          VALUES ('{P1}','pi','s1','why?','why?',1,1);
         INSERT INTO notes(type,status,content,session_id,project_path,created_at,updated_at,harness)
          VALUES ('smart','active','project note','s1','{P1}',1,1,'pi');"
    )).unwrap();
    a.archive(ARCHIVED, &["s1"]).await;
    let db = Arc::clone(a.module.inner.db.as_ref().unwrap());
    let (done, finished) = std::sync::mpsc::channel();
    a.module
        .journal()
        .change(|_| {
            let db = Arc::clone(&db);
            let done = done.clone();
            std::thread::spawn(move || {
                joins::apply(&db, &join(1, P1, P2)).unwrap();
                done.send(()).unwrap();
            });
            finished
                // Linux: <0.48 s; Windows Arm estimate at 25x: 12 s.
                .recv_timeout(std::time::Duration::from_secs(600))
                .expect("the join must commit without acquiring the held journal lock");
        })
        .unwrap();
    // A corrupt journal file: the next join still moves every row.
    std::fs::write(journal_file::path(&a.db), "not a journal").unwrap();
    joins::apply(&db, &join(2, P2, P3)).unwrap();
    let conn = a.conn();
    let tables: Vec<String> = conn
        .prepare("SELECT m.name FROM sqlite_master m WHERE m.type='table' AND EXISTS (SELECT 1 FROM pragma_table_info(m.name) WHERE name='project_path') AND m.name NOT LIKE '%fts%'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for table in tables {
        for old in [P1, P2] {
            assert_eq!(
                count(
                    &conn,
                    &format!("SELECT count(*) FROM \"{table}\" WHERE project_path='{old}'")
                ),
                0,
                "{table} {old}"
            );
        }
    }
    assert!(joins::applied(&conn, &join(2, P2, P3)).unwrap());
    assert!(projects_of_s1(&conn).iter().all(|p| p.ends_with(P3)));
}

/// Crash a plain move back (same lineage) at every write point, with a
/// join recorded between import and activate, and finish it after a
/// restart: always activated, rows under the joined id, the recorded
/// baseline equal to the rows, and a repeat replays.
#[tokio::test]
async fn r3_crash_at_every_write_of_a_plain_move_back_after_a_join() {
    async fn staged() -> (Machine, Machine) {
        let (a, b) = machines(&["s1"]);
        seed_closed(&a, P1);
        move_session(&a, &b, CUT, "machine-b").await;
        b.conn()
            .execute(
                "UPDATE notes SET content='changed on b' WHERE session_id='s1'",
                [],
            )
            .unwrap();
        b.send_out(BACK, &["s1"]).await;
        assert_eq!(a.diverged(BACK, &["s1"]).await.unwrap(), ["at_cut"]);
        a.op("import", BACK, &["s1"]).await.unwrap();
        b.release(BACK, &["s1"], "machine-a").await;
        joins::apply(a.module.inner.db.as_ref().unwrap(), &join(1, P1, P2)).unwrap();
        (a, b)
    }
    let (a, b) = staged().await;
    drop(b);
    let image = a.into_image().await;
    let probe = image.machine();
    let plan = Plan::record();
    stopped_at(&plan, probe.op("activate", BACK, &["s1"]))
        .await
        .unwrap()
        .unwrap();
    let points = plan.passed();
    eprintln!("PLAIN MOVE BACK write points: {}", points.len());
    let expected_rows = probe.marked_fingerprint("s1");
    for (index, point) in points.iter().enumerate() {
        let occurrence = points[..index].iter().filter(|p| *p == point).count();
        let a = image.machine();
        let crash = Plan::at(point, occurrence, Mode::Crash);
        assert!(
            stopped_at(&crash, a.op("activate", BACK, &["s1"]))
                .await
                .is_none(),
            "{point}#{occurrence}"
        );
        let a = reboot_machine(a, true).await;
        if a.moving("s1") == Some((BACK.into(), MovingState::Staged)) {
            // Stopped before activation began: the driver repeats activate.
            assert_eq!(a.gate("s1"), Err(SESSION_MOVING), "{point}");
            assert_eq!(
                a.op("activate", BACK, &["s1"]).await.unwrap(),
                json!({}),
                "{point}"
            );
        } else {
            assert_eq!(a.status(BACK).await, "activated", "{point}#{occurrence}");
            assert_eq!(
                a.op("activate", BACK, &["s1"]).await.unwrap(),
                json!({}),
                "{point}"
            );
        }
        assert_eq!(a.gate("s1"), Ok(()), "{point}");
        assert_eq!(
            a.marked_fingerprint("s1"),
            expected_rows,
            "{point}#{occurrence}"
        );
        assert_eq!(
            a.entry("s1").unwrap().baseline,
            Some(expected_rows.clone()),
            "{point}#{occurrence}"
        );
        assert!(
            projects_of_s1(&a.conn()).iter().all(|p| p.ends_with(P2)),
            "{point}#{occurrence} {:?}",
            projects_of_s1(&a.conn())
        );
    }
}

async fn plain_move_back_staged_after_a_join() -> (Machine, Machine) {
    let (a, b) = machines(&["s1"]);
    seed_closed(&a, P1);
    move_session(&a, &b, CUT, "machine-b").await;
    b.conn()
        .execute(
            "UPDATE notes SET content='changed on b' WHERE session_id='s1'",
            [],
        )
        .unwrap();
    b.send_out(BACK, &["s1"]).await;
    a.op("import", BACK, &["s1"]).await.unwrap();
    b.release(BACK, &["s1"], "machine-a").await;
    joins::apply(a.module.inner.db.as_ref().unwrap(), &join(1, P1, P2)).unwrap();
    (a, b)
}

/// An activation the build before this round began (it left the closed
/// copy's unmarked baseline in the journal when it recorded `Activating`)
/// and this build finishes after its plan was lost: the raw fallback must
/// describe the installed, joined rows.
#[tokio::test]
async fn r3_previous_build_started_this_build_finishes() {
    let (a, _b) = plain_move_back_staged_after_a_join().await;
    let crash = Plan::at("activate installing", 0, Mode::Crash);
    assert!(stopped_at(&crash, a.op("activate", BACK, &["s1"]))
        .await
        .is_none());
    let raw_closed = a.fingerprint("s1").digest;
    a.module
        .journal()
        .change(|c| c.session_mut(RUNNER, HARNESS, "s1").baseline = Some(raw_closed.clone()))
        .unwrap();
    let a = reboot_machine(a, true).await;
    assert_eq!(a.status(BACK).await, "activated");
    let saved = a.entry("s1").unwrap().baseline.unwrap();
    eprintln!(
        "OLD-STARTED saved={saved} raw_now={} marked_now={}",
        a.fingerprint("s1").digest,
        a.marked_fingerprint("s1")
    );
    assert!(projects_of_s1(&a.conn()).iter().all(|p| p.ends_with(P2)));
    assert_eq!(saved, a.fingerprint("s1").digest);
    assert_eq!(a.diverged(BACK, &["s1"]).await.unwrap(), ["at_cut"]);
}

/// The reverse: this build stages the plan and stops; the build before
/// finishes it with its own `resume` and `done`, which are unchanged
/// functions. What baseline would it record?
#[tokio::test]
async fn r3_this_build_started_previous_build_finishes() {
    let (probe, _pb) = plain_move_back_staged_after_a_join().await;
    let plan = Plan::record();
    stopped_at(&plan, probe.op("activate", BACK, &["s1"]))
        .await
        .unwrap()
        .unwrap();
    let points = plan.passed();
    let installing = points
        .iter()
        .position(|p| p == "activate installing")
        .unwrap();
    let (index, point) = points
        .iter()
        .enumerate()
        .skip(installing + 1)
        .find(|(_, p)| p.starts_with("commit agent_data/"))
        .expect("a commit after installing began");
    let occurrence = points[..index].iter().filter(|p| *p == point).count();
    eprintln!(
        "ROLLBACK crash at {point}#{occurrence}; points after installing: {:?}",
        &points[installing..]
    );
    let (a, _b) = plain_move_back_staged_after_a_join().await;
    let crash = Plan::at(point, occurrence, Mode::Crash);
    assert!(stopped_at(&crash, a.op("activate", BACK, &["s1"]))
        .await
        .is_none());
    let contents = a.module.journal().contents().unwrap();
    let body = contents.cuts[BACK].imported[0].body.clone();
    let key = crate::agent_data::install::key(BACK, HARNESS, "s1");
    let mut conn = a.conn();
    let record = crate::move_batches::record(&conn, &key).unwrap();
    eprintln!("ROLLBACK cursor record {record:?}");
    assert!(crate::agent_data::install::resume(&mut conn, &key).unwrap());
    // `install::done`, the same function in the build before, inlined.
    let previous = crate::move_batches::record(&conn, &key)
        .unwrap()
        .filter(|record| record["state"] == "done")
        .map(|record| record["baseline"].as_str().unwrap_or(&body).to_owned())
        .unwrap();
    let raw_now = a.fingerprint("s1").digest;
    eprintln!("ROLLBACK previous build would record {previous}; installed raw rows {raw_now}");
    assert!(projects_of_s1(&a.conn()).iter().all(|p| p.ends_with(P2)));
    assert_ne!(
        previous, raw_now,
        "the previous build records a baseline that matches"
    );
}
