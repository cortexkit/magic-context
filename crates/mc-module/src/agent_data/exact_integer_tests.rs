use super::restore::{dump, seal_snapshot, snapshot_at, ARCHIVED, RESTORE};
use super::*;
use crate::agent_data::crash::{self, Mode, Plan};

const SAFE: i64 = 9_007_199_254_740_991;

fn assert_not_exportable(error: &ErrorBody) {
    assert_eq!(code(error), "not_exportable", "{error:?}");
    assert_eq!(
        error.message,
        "notes.updated_at holds an integer that cannot be carried exactly"
    );
}

#[tokio::test]
async fn inexact_carried_integers_refuse_prepare_before_any_ref_freezes() {
    // Both workflows start with the same prepare op. The archive target
    // arrives only on release, which this refusal never reaches.
    for (cut, value) in [
        (CUT, i64::MAX),
        (ARCHIVED, i64::MAX),
        (CUT, SAFE + 2),
        (ARCHIVED, i64::MIN),
    ] {
        let (a, _) = machines(&["s1", "s2"]);
        seed(&a.conn(), "s1", PROJECT);
        seed(&a.conn(), "s2", PROJECT);
        a.conn()
            .execute(
                "UPDATE notes SET updated_at=?1 WHERE session_id='s2'",
                [value],
            )
            .unwrap();
        let before = dump(&a.conn());
        let journal = journal_file::path(&a.db);
        let before_journal = std::fs::read(&journal).ok();
        let plan = Plan::record();
        let error = crash::PLAN
            .scope(Arc::clone(&plan), a.op("prepare", cut, &["s1", "s2"]))
            .await
            .unwrap_err();
        assert_not_exportable(&error);
        assert!(
            plan.passed().is_empty(),
            "prepare should refuse before the first ref: {:?}",
            plan.passed()
        );
        assert_eq!(dump(&a.conn()), before);
        assert_eq!(std::fs::read(journal).ok(), before_journal);
        assert_open_without_files_or_admission(&a, cut).await;
    }
}

async fn assert_open_without_files_or_admission(a: &Machine, cut: &str) {
    assert_eq!(a.status(cut).await, "none");
    for session in ["s1", "s2"] {
        assert_eq!(a.gate(session), Ok(()));
        assert!(a.entry(session).is_none());
    }
    assert!(
        !source::cut_folder(&a.db, cut).exists(),
        "no staged file survives the refusal"
    );
    let door = a.shared.door.lock().unwrap();
    assert!(door.streams.is_empty(), "no bytes left the module");
    assert!(door.sealed.is_empty());
}

#[tokio::test]
async fn an_integer_written_after_preflight_unwinds_the_entire_prepare() {
    for (index, changed) in ["s1", "s2"].into_iter().enumerate() {
        let (a, _) = machines(&["s1", "s2"]);
        seed(&a.conn(), "s1", PROJECT);
        seed(&a.conn(), "s2", PROJECT);
        let before = dump(&a.conn());
        let plan = Plan::at("prepare ready to freeze", index, Mode::Pause);
        let (reply, ()) = tokio::join!(
            crash::PLAN.scope(Arc::clone(&plan), a.op("prepare", CUT, &["s1", "s2"])),
            async {
                plan.reached().await;
                let earlier = source::snapshot_file(&a.db, CUT, &source::session_ref(&key("s1")));
                assert_eq!(
                    earlier.exists(),
                    index != 0,
                    "only the earlier valid ref can be written"
                );
                a.conn()
                    .execute(
                        "UPDATE notes SET updated_at=?1 WHERE session_id=?2",
                        params![i64::MAX, changed],
                    )
                    .unwrap();
                plan.go_on();
            }
        );
        assert_not_exportable(&reply.unwrap_err());
        assert_eq!(
            plan.passed()
                .iter()
                .filter(|point| *point == "prepare snapshot written")
                .count(),
            index
        );
        assert_open_without_files_or_admission(&a, CUT).await;
        assert_eq!(
            a.conn()
                .query_row(
                    "SELECT updated_at FROM notes WHERE session_id=?1",
                    [changed],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            i64::MAX
        );
        a.conn()
            .execute(
                "UPDATE notes SET updated_at=1 WHERE session_id=?1",
                [changed],
            )
            .unwrap();
        assert_eq!(
            dump(&a.conn()),
            before,
            "except for the injected write the store is unchanged"
        );
    }
}

#[tokio::test]
async fn both_endpoints_of_the_exact_integer_range_travel_unchanged() {
    for file in [false, true] {
        let (a, b) = machines(&["s1"]);
        seed(&a.conn(), "s1", PROJECT);
        a.conn()
            .execute(
                "UPDATE notes SET created_at=?1,updated_at=?2",
                params![-SAFE, SAFE],
            )
            .unwrap();
        if file {
            a.archive(ARCHIVED, &["s1"]).await;
            super::restore::restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
            b.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
                .await
                .unwrap();
            b.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
                .await
                .unwrap();
        } else {
            move_session(&a, &b, CUT, "machine-b").await;
        }
        let times = b
            .conn()
            .query_row("SELECT created_at,updated_at FROM notes", [], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap();
        assert_eq!(times, (-SAFE, SAFE));
    }
}

fn snapshot_with_integer(machine: &Machine, integer: &str) -> Vec<u8> {
    let snapshot = snapshot_at(
        machine,
        "s1",
        crate::agent_data::formats::WIRE_SCHEMA_VERSION,
    );
    let end = 4 + u32::from_be_bytes(snapshot[..4].try_into().unwrap()) as usize;
    let mut header: snapshot::Header = serde_json::from_slice(&snapshot[4..end]).unwrap();
    let mut body = String::new();
    let mut changed = 0;
    for row in std::str::from_utf8(&snapshot[end..])
        .unwrap()
        .split_inclusive('\n')
    {
        if row.starts_with("[\"notes\",") {
            assert!(row.contains("\"updated_at\":1"));
            body.push_str(&row.replacen(
                "\"updated_at\":1",
                &format!("\"updated_at\":{integer}"),
                1,
            ));
            changed += 1;
        } else {
            body.push_str(row);
        }
    }
    assert_eq!(changed, 1);
    header.body_sha256 = snapshot::sha256_hex(body.as_bytes());
    let header = crate::agent_data::service::canonical(&header);
    let mut encoded = (header.len() as u32).to_be_bytes().to_vec();
    encoded.extend(header);
    encoded.extend(body.into_bytes());
    encoded
}

#[tokio::test]
async fn a_snapshot_with_a_number_beyond_the_exact_integer_range_is_never_staged() {
    for number in [
        "9007199254740992",
        "9223372036854776000",
        "9007199254740993",
        "-9223372036854775808",
    ] {
        let (a, b) = machines(&["s1"]);
        seed(&a.conn(), "s1", PROJECT);
        seal_snapshot(&a.shared, RESTORE, "s1", &snapshot_with_integer(&a, number));
        let before = dump(&b.conn());
        let journal = journal_file::path(&b.db);
        let before_journal = std::fs::read(&journal).ok();
        let error = b
            .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap_err();
        assert_eq!(code(&error), "incompatible_version", "{error:?}");
        assert!(
            error.message.contains(
                "file holds a number in notes.updated_at that cannot have been carried exactly"
            ),
            "{error:?}"
        );
        assert_eq!(dump(&b.conn()), before);
        assert_eq!(std::fs::read(journal).ok(), before_journal);
        assert_eq!(b.status(RESTORE).await, "none");
        assert_eq!(b.gate("s1"), Ok(()));
        assert!(!source::cut_folder(&b.db, RESTORE).exists());
    }
}
