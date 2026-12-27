use super::*;
use crate::user_commands::delete_approval::{ask, Approval, Check, Command, Targets};

#[tokio::test]
async fn the_note_sink_rejects_a_yes_for_another_run_project_or_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    ContextDb::create_for_tests(&path).unwrap();
    let db = ContextDb::open(&path).unwrap();
    let ids = db.with_connection(|conn| {
        ["First note", "Second note"].map(|content| {
            conn.execute(
                "INSERT INTO notes(type, status, content, session_id, harness, project_path, created_at, updated_at)
                 VALUES ('session', 'active', ?1, 's1', 'mock', 'project', 5, 5)",
                [content],
            )
            .unwrap();
            conn.last_insert_rowid()
        })
    });
    let notes = project_notes(&db, None, "project", &ids, "ids").unwrap();
    for (approved_project, actual_notes, actual_id) in [
        ("project", &notes[..1], "different-run"),
        ("different-project", &notes[..1], "approved-run"),
        ("project", &notes[1..], "approved-run"),
    ] {
        let Approval::Notes(approval) = ask(
            Check::Fake(&|_, _| Box::pin(async { Ok(()) })),
            Command::Note,
            "approved-run",
            Targets::Notes(approved_project, &notes[..1]),
        )
        .await
        .unwrap() else {
            panic!("the check approved a different target kind");
        };
        assert!(
            matches!(
                delete(&db, None, "project", actual_notes, approval, actual_id),
                Err(Refused::Reply(refusal)) if refusal.outcome == "preview_stale"
            ),
            "the note sink accepted an approval for another run, project, or target"
        );
        assert_eq!(
            project_notes(&db, None, "project", &ids, "ids").unwrap(),
            notes
        );
    }
}
