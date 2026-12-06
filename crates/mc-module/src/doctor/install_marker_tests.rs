use super::*;
use crate::retire::{delete, rows};
use serde_json::json;

#[test]
fn retire_and_doctor_classify_the_install_receipt_with_or_without_the_completion_field() {
    let mut findings = Vec::new();
    for marked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::retire::tests::fixture_tests::store(dir.path());
        let session = "installed-chat";
        let agent = "retired-agent";
        let cut = "0123456789abcdef0123456789abcdef";
        let key = crate::agent_data::install::key(cut, "pi", session);
        let mut receipt = json!({"cut":cut, "harness":"pi", "session":session, "state":"done", "batches":0, "next":0});
        if marked {
            receipt["chat_complete"] = true.into();
        }
        conn.execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            rusqlite::params![key, receipt.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,'pi','chat text',1,1)",
            [session],
        ).unwrap();
        let mut report = Vec::new();
        retire_store_not_known(&conn, &[], &mut report).unwrap();
        assert!(report.is_empty(), "the progress key is a known family");
        // A missing progress row on another chat still produces a finding.
        rows::name_plan(
            &conn,
            &["another-chat".into()],
            "agent_data_install:missing",
        )
        .unwrap();
        report_missing_plans(
            &rows::missing_plan_records(&conn).unwrap(),
            None,
            &mut report,
        );
        assert!(!report.is_empty());
        retire_left_stored(&conn, &[], &mut report).unwrap();
        findings.push(report);

        rows::begin_delete(&conn, session, agent, 1).unwrap();
        delete::delete_session(&mut conn, delete::Target { session, agent }).unwrap();
        let notes: i64 = conn
            .query_row(
                "SELECT count(*) FROM notes WHERE session_id=?1",
                [session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(notes, 0);
        // Retire keeps the stored receipt without inspecting its members.
        assert_eq!(
            crate::move_batches::record(&conn, &key).unwrap(),
            Some(receipt)
        );
    }
    assert_eq!(findings[0], findings[1]);
}
