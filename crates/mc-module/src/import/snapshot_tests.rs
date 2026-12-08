use super::*;

#[test]
fn sqlite_backup_failure_has_its_own_cause_and_removes_the_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = Connection::open_in_memory().unwrap();
    source
        .execute_batch(
            "CREATE TABLE fixture (data BLOB); INSERT INTO fixture VALUES (randomblob(65536));",
        )
        .unwrap();
    let attempt = || {
        let mut snapshot = create(&dir.path().join("mc.db"))?;
        snapshot.connection =
            Connection::open_with_flags(snapshot.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        backup_into(&source, snapshot.connection())?;
        Ok::<_, Refusal>(snapshot)
    };
    match attempt().unwrap_err() {
        Refusal::StoreUnavailable {
            detail:
                Cause {
                    cause: StoreUnavailableCause::SnapshotFailed,
                },
            message,
        } => assert!(
            message.contains("attempt to write a readonly database"),
            "{message}"
        ),
        other => panic!("unexpected refusal: {other:?}"),
    }
    assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
}
