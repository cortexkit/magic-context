use super::*;

#[tokio::test]
async fn move_release_journal_matches_the_legacy_bytes() {
    let f = Fixture::new();
    seed(&f.conn(), "s1", "content");
    f.bind("s1");
    f.prepare(CUT, &["s1"]).await.unwrap();
    f.export(CUT, &["s1"]).await.unwrap();
    assert_eq!(
        f.release(CUT, &["s1"], "mac-b", Some(BOX)).await.unwrap(),
        json!({"enforced": true})
    );
    let bytes = std::fs::read(journal_file::path(&f.db)).unwrap();
    assert_eq!(
        std::str::from_utf8(&bytes).unwrap(),
        include_str!("../../testdata/agent-data-legacy-move-journal.json"),
    );
    let refused = f.module.journal().gate().check(&key("s1")).unwrap_err();
    assert_eq!(refused.code, SESSION_MOVED);
    assert_eq!(refused.detail, Some(json!({"holder": BOX})));
    assert_eq!(
        refused.message,
        format!("Session pi/s1 was moved to computer {BOX} by agent-data cut {CUT} and is no longer served here.")
    );
}
