use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};

#[test]
fn runner_only_move_refuses_an_indexed_chat_without_writing_either_store() {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("context.db");
    let state = dir.path().join("sessions.db");
    let db = ContextDb::create_for_tests(&context).unwrap();
    let store = Store::open(&state).unwrap();
    let mut conn = Connection::open(&context).unwrap();
    let entry = Entry::new(
        1,
        "same-1",
        Role::User,
        1,
        vec![Part::new(
            "text",
            PartBody::Text {
                text: "A searchable message".into(),
            },
        )],
    );
    crate::search::messages::index(&mut conn, "opencode2", "shared", &[entry]).unwrap();
    assert_eq!(
        crate::search::messages::watermark(&conn, "shared").unwrap(),
        1
    );
    let images = || {
        [&context, &state].map(|path| {
            Connection::open(path)
                .unwrap()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            std::fs::read(path).unwrap()
        })
    };
    let before = images();
    let refusal = move_in(
        db,
        &store,
        &crate::pass::Settings::default().into(),
        &compat_tests::runner_only_request(),
    )
    .unwrap_err();
    assert_eq!(refusal, format!("invalid_request: {RUNNER_ONLY_GUIDANCE}"));
    let plan = runner::progress_key("opencode2", "shared");
    assert_eq!(
        crate::move_batches::saved_unit_count(&conn, &plan).unwrap(),
        0
    );
    assert!(images() == before);
}
