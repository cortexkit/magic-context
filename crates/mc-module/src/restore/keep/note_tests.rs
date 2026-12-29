use super::*;

#[test]
fn a_corrected_smart_note_keeps_its_backup_row_and_remembered_number() {
    let f = Fixture::new();
    let backup = db(&f.backup);
    let undo = db(&f.undo);
    backup
        .execute_batch(
            "INSERT INTO notes(id,type,status,content,project_path,created_at,updated_at) VALUES
           (1,'smart','active','Corrected wording','pj-restore',4,4),
           (6,'smart','active','Original wording with text overlap','pj-restore',4,4),
           (7,'smart','active','Original wording','pj-restore',4,4),
           (8,'smart','active','Later deleted','pj-restore',4,4);
         INSERT INTO notes(id,type,content,session_id,harness,created_at,updated_at)
           VALUES (9,'session','Original session note','shared-chat','pi',4,4);",
        )
        .unwrap();
    undo.execute_batch(
        "INSERT INTO notes(id,type,status,content,project_path,created_at,updated_at) VALUES
           (6,'smart','active','Corrected wording','pj-restore',4,9),
           (7,'smart','dismissed','New wording for the original','pj-restore',4,9);
         INSERT INTO notes(id,type,content,session_id,harness,created_at,updated_at)
           VALUES (9,'session','Later session note','shared-chat','pi',4,9);
         INSERT INTO session_moved_numbers(session_id,harness,memories,notes)
           VALUES ('local-chat','pi','[]','[[98,6],[99,7]]');",
    )
    .unwrap();
    summary(&backup, "shared-chat", 1);
    summary(&undo, "shared-chat", 1);
    summary(&undo, "local-chat", 1);
    drop((backup, undo));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let rows: Vec<(i64, String, String, i64)> = db
            .prepare("SELECT id,content,status,updated_at FROM notes ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (1, "Corrected wording".into(), "active".into(), 4),
                (
                    6,
                    "Original wording with text overlap".into(),
                    "active".into(),
                    4
                ),
                (7, "Original wording".into(), "active".into(), 4),
                (8, "Later deleted".into(), "active".into(), 4),
                (9, "Original session note".into(), "active".into(), 4),
            ]
        );
        let old = crate::moved_numbers::load(db, HARNESS, "local-chat")
            .unwrap()
            .unwrap();
        let scope = crate::context_db::NoteScope {
            harness: HARNESS.into(),
            session: "local-chat".into(),
            project: Some(PROJECT.into()),
        };
        assert_eq!(
            crate::moved_numbers::note_read(db, &old, &scope, 98)
                .unwrap()
                .0,
            [6]
        );
        assert_eq!(
            crate::moved_numbers::note_read(db, &old, &scope, 99)
                .unwrap()
                .0,
            [7]
        );
    });
}

#[test]
fn a_smart_note_id_allocated_during_restore_is_not_backup_identity() {
    let f = Fixture::new();
    let backup = db(&f.backup);
    let undo = db(&f.undo);
    backup
        .execute_batch(
            "INSERT INTO notes(id,type,content,project_path,created_at,updated_at) VALUES
           (1,'smart','Another project note','pj-other',4,4),
           (2,'smart','Old backup note from a different time','pj-restore',3,3),
           (4,'smart','Backup note','pj-restore',4,4);",
        )
        .unwrap();
    undo.execute_batch(
        "INSERT INTO notes(id,type,content,project_path,created_at,updated_at) VALUES
           (1,'smart','First local note','pj-restore',4,7),
           (2,'smart','Local note from a different time','pj-restore',4,7),
           (5,'smart','Second local note','pj-restore',4,7);",
    )
    .unwrap();
    drop((backup, undo));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        let notes: Vec<String> = db
            .prepare("SELECT content FROM notes WHERE id>4 ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            notes,
            [
                "First local note",
                "Local note from a different time",
                "Second local note"
            ]
        );
    });
}
