//! A restore of an archived agent from a file (agent-data 0.4.2): a move
//! back whose cut Entorhinal seals from the archive file, with every
//! receiver step naming the cut the file was sealed under as `sourceCutId`.
//! In these tests the file's bytes are the door stream the archive's
//! `export` admitted, sealed again under the restore's own cut.

use super::*;

#[path = "r2_cross.rs"]
mod cross_tests;
#[path = "retire_restore_tests.rs"]
mod retire_restore;
use crate::agent_data::formats::{self, TestShapes};

/// The cut the archive file was sealed under.
pub(super) const ARCHIVED: &str = "7f3a9c2e5b8d41f6a0c3e9b7d2f84a15";
/// A later archive of the same agent, after it was restored once.
const ARCHIVED_AGAIN: &str = "8e4b0d3f6c9e52a7b1d4fac8e3a95b26";
/// The restore's own cut.
pub(super) const RESTORE: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
/// Another restore's cut.
pub(super) const RESTORE_AGAIN: &str = "b2c3d4e5f60718293a4b5c6d7e8f90a1";
/// A cut id no archive was sealed under.
const UNRELATED: &str = "c3d4e5f60718293a4b5c6d7e8f90a1b2";
pub(super) const ARCHIVE_ID: &str = "112233445566778899aabbccddeeff00";
/// A cut sealed over a snapshot of a store version this build cannot read.
pub(super) const UNREADABLE: &str = "d4e5f60718293a4b5c6d7e8f90a1b2c3";

/// `release` of the sessions to the archive file.
pub(super) fn archive_id_params(cut: &str, names: &[&str]) -> Value {
    json!({"refs": refs(names), "cutId": cut, "archive": ARCHIVE_ID})
}

impl Machine {
    /// Prepare, export and release the sessions to an archive file.
    pub(super) async fn archive(&self, cut: &str, names: &[&str]) {
        self.send_out(cut, names).await;
        assert_eq!(
            self.call("agent_data.release", archive_id_params(cut, names))
                .await
                .unwrap(),
            json!({"enforced": true})
        );
    }

    /// One receiver step of a restore, naming the archive's cut when given.
    pub(super) async fn restore(
        &self,
        op: &str,
        cut: &str,
        source: Option<&str>,
        names: &[&str],
    ) -> Result<Value, ErrorBody> {
        self.call(
            &format!("agent_data.{op}"),
            restore_params(cut, source, names),
        )
        .await
    }

    /// The journal file's bytes.
    pub(super) fn journal_bytes(&self) -> Vec<u8> {
        std::fs::read(journal_file::path(&self.db)).unwrap()
    }
}

pub(super) fn restore_params(cut: &str, source: Option<&str>, names: &[&str]) -> Value {
    let mut params = json!({"refs": refs(names), "cutId": cut});
    if let Some(source) = source {
        params["sourceCutId"] = json!(source);
    }
    params
}

/// Seal `restore` on the door with the bytes the archive under `archived`
/// holds for the session, as Entorhinal seals a restore from the file.
pub(super) fn restore_file(shared: &Shared, archived: &str, restore: &str, session: &str) {
    let stream = source::session_ref(&key(session));
    let mut door = shared.door.lock().unwrap();
    let sealed = door.sealed[&(archived.to_owned(), stream.clone())].clone();
    door.sealed.insert((restore.to_owned(), stream), sealed);
}

/// Every fact reserved under the cut's key, in any publication.
fn reserved_under(conn: &Connection, cut: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM memory_pending_facts WHERE reserved_stage_key = ?1",
        [format!("agent-data:{cut}")],
        |row| row.get(0),
    )
    .unwrap()
}

/// Every row of every table, rendered, so two states of a store compare
/// whole.
pub(super) fn dump(conn: &Connection) -> Vec<String> {
    let tables: Vec<(String, String)> = conn
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut lines = Vec::new();
    for (table, sql) in tables {
        lines.push(sql);
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let width = statement.column_count();
        let mut rows: Vec<String> = statement
            .query_map([], |row| {
                (0..width)
                    .map(|index| row.get::<_, rusqlite::types::Value>(index))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .map(|row| format!("{table} {:?}", row.unwrap()))
            .collect();
        rows.sort();
        lines.extend(rows);
    }
    lines
}

#[tokio::test]
async fn moving_and_restoring_a_chat_leaves_each_computers_removal_reviews_in_place() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let read = |machine: &Machine| {
        machine
            .conn()
            .prepare(
                "SELECT json_array(review_digest, project_id, expires_at_ms, groups_json)
                      FROM project_removal_reviews ORDER BY review_digest",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    for (machine, digest) in [(&a, "review-from-a"), (&b, "review-from-b")] {
        machine.conn().execute(
            "INSERT INTO project_removal_reviews (review_digest, project_id, expires_at_ms, groups_json)
             VALUES (?1, ?2, 4000000000000, ?3)",
            params![digest, PROJECT, r#"[{"group":"chats"}]"#],
        ).unwrap();
    }
    let before = (read(&a), read(&b));
    move_session(&a, &b, CUT, "machine-b").await;
    assert_eq!((read(&a), read(&b)), before);

    b.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!((read(&a), read(&b)), before);
}

/// On the Mac that archived the agent, a restore is a move back: `diverged`
/// answers from the hidden rows, `import` stages the file's snapshot,
/// `activate` replaces the hidden rows with it, clears the tombstone and
/// lets the session start. The facts the archive's release left reserved
/// under its cut are replaced with the file's, waiting again, so nothing
/// stays reserved under the archive's cut. Repeats compare `sourceCutId`
/// with the rest of the request.
#[tokio::test]
async fn a_restore_on_the_mac_that_archived_replaces_the_hidden_copy_and_lifts_the_tombstone() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let before = a.fingerprint("s1");
    a.archive(ARCHIVED, &["s1"]).await;
    assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
    assert_eq!(
        facts(&a.conn(), "pub-s1"),
        [reserved(0, ARCHIVED), applied(1)]
    );
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");

    // diverged carries no sourceCutId; the contract refuses it there.
    let refused = a
        .restore("diverged", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "invalid_request");
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);

    let imported = a
        .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
    assert_eq!(
        a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        imported
    );
    for changed in [None, Some(UNRELATED)] {
        let refused = a
            .restore("import", RESTORE, changed, &["s1"])
            .await
            .unwrap_err();
        assert_eq!(code(&refused), "id_reused", "{changed:?}");
    }

    assert_eq!(
        a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        json!({})
    );
    assert_eq!(a.status(RESTORE).await, "activated");
    assert_eq!(a.gate("s1"), Ok(()));
    a.setup("s1").unwrap();
    assert_eq!(a.fingerprint("s1"), before);
    assert_eq!(facts(&a.conn(), "pub-s1"), [waiting(0), applied(1)]);
    assert_eq!(reserved_under(&a.conn(), ARCHIVED), 0);
    assert_eq!(reserved_under(&a.conn(), RESTORE), 0);
    let entry = a.entry("s1").unwrap();
    assert_eq!(
        (entry.moving, entry.released, entry.baseline),
        (None, None, Some(a.marked_fingerprint("s1")))
    );
    assert!(!source::cut_folder(&a.db, RESTORE).exists());

    assert_eq!(
        a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        json!({})
    );
    for changed in [None, Some(UNRELATED)] {
        let refused = a
            .restore("activate", RESTORE, changed, &["s1"])
            .await
            .unwrap_err();
        assert_eq!(code(&refused), "id_reused", "{changed:?}");
    }
    let refused = a
        .restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "invalid_state");

    // The archive's own cut stays released: an import under it is refused.
    let refused = a.op("import", ARCHIVED, &["s1"]).await.unwrap_err();
    assert_eq!(code(&refused), "invalid_state");
}

/// On a Mac that never held the chat, `sourceCutId` changes nothing: the
/// restore is a first-time import, and the rows are the file's.
#[tokio::test]
async fn a_restore_on_a_mac_that_never_held_the_chat_is_a_first_time_import() {
    let (a, c) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let before = a.fingerprint("s1");
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    assert_eq!(c.entry("s1"), None);

    assert_eq!(c.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    c.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    c.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(c.fingerprint("s1"), before);
    assert_eq!(facts(&c.conn(), "pub-s1"), [waiting(0), applied(1)]);
    assert_eq!(reserved_under(&c.conn(), ARCHIVED), 0);
    assert_eq!(c.gate("s1"), Ok(()));
    let entry = c.entry("s1").unwrap();
    assert_eq!((entry.moving, entry.released), (None, None));
    assert_eq!(entry.baseline, Some(a.marked_fingerprint("s1")));
}

/// An agent archived twice, with the older file restored: the tombstone here
/// names the newer archive's cut. The restore logs both cuts once and still
/// goes on, because the hidden rows here are at the baseline the newer
/// archive recorded; the rows afterwards are the older file's. Nothing stays
/// reserved under either archive's cut.
#[tokio::test]
async fn restoring_an_older_archive_over_a_newer_one_logs_both_cuts_and_installs_the_older_rows() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let older = a.fingerprint("s1");
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.conn()
        .execute(
            "UPDATE notes SET content = 'written after the first restore' WHERE session_id = 's1'",
            [],
        )
        .unwrap();
    let newer = a.fingerprint("s1");
    assert_ne!(newer, older);
    a.archive(ARCHIVED_AGAIN, &["s1"]).await;
    assert_eq!(a.entry("s1").unwrap().released.unwrap().cut, ARCHIVED_AGAIN);
    assert_eq!(
        facts(&a.conn(), "pub-s1"),
        [reserved(0, ARCHIVED_AGAIN), applied(1)]
    );

    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    assert_eq!(
        a.diverged(RESTORE_AGAIN, &["s1"]).await.unwrap(),
        ["at_cut"]
    );
    let (imported, log) =
        crate::test_log::logged_async(a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"]))
            .await;
    imported.unwrap();
    let line = "a restore reads an archive sealed under another cut than the one that released the session here";
    assert_eq!(log.matches(line).count(), 1, "{log}");
    let logged = log.lines().find(|logged| logged.contains(line)).unwrap();
    for id in [RESTORE_AGAIN, ARCHIVED, ARCHIVED_AGAIN] {
        assert!(logged.contains(id), "{logged}");
    }
    let (_, log) =
        crate::test_log::logged_async(a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"]))
            .await;
    assert!(!log.contains(line), "a replayed import logs nothing: {log}");

    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(a.fingerprint("s1"), older);
    assert_eq!(a.gate("s1"), Ok(()));
    assert_eq!(facts(&a.conn(), "pub-s1"), [waiting(0), applied(1)]);
    for cut in [ARCHIVED, ARCHIVED_AGAIN, RESTORE_AGAIN] {
        assert_eq!(reserved_under(&a.conn(), cut), 0, "{cut}");
    }
}

/// A restore whose tombstone names the same cut as `sourceCutId` logs no
/// mismatch.
#[tokio::test]
async fn a_restore_of_the_archive_that_released_the_session_logs_no_mismatch() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    let (imported, log) =
        crate::test_log::logged_async(a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])).await;
    imported.unwrap();
    assert!(
        !log.contains("a restore reads an archive sealed under another cut"),
        "{log}"
    );
}

/// An abort before activation removes the staged file and nothing else: the
/// rows, the tombstone and the baseline stay, so the agent is still archived
/// here. The store is as it was before the restore, and the journal too,
/// except for the restore cut's own record.
#[tokio::test]
async fn an_abort_before_activation_leaves_the_store_and_journal_as_before_the_restore() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    let journal = a.journal_bytes();
    let rows = dump(&a.conn());
    let gated = a.module.journal().gate().check(&key("s1")).unwrap_err();
    assert_eq!(gated.detail, Some(json!({"archive": ARCHIVE_ID})));

    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert!(source::cut_folder(&a.db, RESTORE).exists());
    assert_eq!(
        a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        json!({})
    );
    assert_eq!(a.status(RESTORE).await, "aborted");
    assert!(!source::cut_folder(&a.db, RESTORE).exists());
    assert_eq!(dump(&a.conn()), rows);
    let mut after = journal_file::parse(&a.journal_bytes()).unwrap();
    assert!(after.cuts.remove(RESTORE).is_some());
    assert_eq!(
        String::from_utf8(serde_json::to_vec_pretty(&after).unwrap()).unwrap(),
        String::from_utf8(journal.clone()).unwrap()
    );
    assert_eq!(
        a.module.journal().gate().check(&key("s1")).unwrap_err(),
        gated
    );

    // The abort repeats; a changed or dropped sourceCutId is another request.
    assert_eq!(
        a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        json!({})
    );
    for changed in [None, Some(UNRELATED)] {
        let refused = a
            .restore("abort", RESTORE, changed, &["s1"])
            .await
            .unwrap_err();
        assert_eq!(code(&refused), "id_reused", "{changed:?}");
    }
    assert_eq!(dump(&a.conn()), rows);
}

/// Once a restore's install is recorded it is finished, never undone: the
/// abort is refused. A restart finishes the install and records the
/// activate request the driver repeats, `sourceCutId` included, so the
/// driver's repeat replays.
#[tokio::test]
async fn a_restore_install_cut_short_refuses_abort_and_a_restart_records_the_drivers_request() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let before = a.fingerprint("s1");
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let lock = hold_store(&a);
    let refused = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "unavailable");
    assert_eq!(
        a.moving("s1"),
        Some((RESTORE.into(), MovingState::Activating))
    );
    let refused = a
        .restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "invalid_state");
    drop(lock);

    let a = a.restart().await;
    assert_eq!(a.status(RESTORE).await, "activated");
    assert_eq!(a.fingerprint("s1"), before);
    assert_eq!(a.gate("s1"), Ok(()));
    let record = a.module.journal().contents().unwrap().cuts[RESTORE].clone();
    let recorded: Value =
        serde_json::from_str(&record.receipts["agent_data.activate"].request).unwrap();
    assert_eq!(recorded["sourceCutId"], ARCHIVED);
    assert_eq!(
        a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        json!({})
    );
    let refused = a
        .restore("activate", RESTORE, Some(UNRELATED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "id_reused");
}

/// A build that predates `sourceCutId` can finish an interrupted restore
/// at startup. Its activate receipt lacks the source cut in the import
/// receipt. Only the driver's exact original restore request replays it.
#[tokio::test]
async fn a_restore_step_recorded_without_source_cut_replays_for_the_imports_source_cut() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");

    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    // The old build's startup records the same receipt without the member.
    a.module
        .journal()
        .change(|contents| {
            let receipt = contents
                .cuts
                .get_mut(RESTORE)
                .unwrap()
                .receipts
                .get_mut("agent_data.activate")
                .unwrap();
            let mut params: Value = serde_json::from_str(&receipt.request).unwrap();
            params
                .as_object_mut()
                .unwrap()
                .remove("sourceCutId")
                .unwrap();
            receipt.request =
                String::from_utf8(crate::agent_data::service::canonical(&params)).unwrap();
        })
        .unwrap();
    let record = a.module.journal().contents().unwrap().cuts[RESTORE].clone();
    assert!(!record.receipts["agent_data.activate"]
        .request
        .contains("sourceCutId"));
    assert_eq!(
        a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        json!({})
    );
    for changed in [None, Some(UNRELATED)] {
        let refused = a
            .restore("activate", RESTORE, changed, &["s1"])
            .await
            .unwrap_err();
        assert_eq!(code(&refused), "id_reused");
    }
}

/// A move between two Macs, with no `sourceCutId` anywhere, records the
/// receipts it recorded before 0.4.2: the same request text.
#[tokio::test]
async fn a_plain_move_records_requests_without_source_cut() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    move_session(&a, &b, CUT, "machine-b").await;
    let record = b.module.journal().contents().unwrap().cuts[CUT].clone();
    let expected = serde_json::to_string(&json!({"cutId": CUT, "refs": refs(&["s1"])})).unwrap();
    for op in ["agent_data.import", "agent_data.activate"] {
        assert_eq!(record.receipts[op].request, expected, "{op}");
    }
}

/// The session's rows read at store `version`, as a snapshot.
pub(super) fn snapshot_at(machine: &Machine, session: &str, version: i64) -> Vec<u8> {
    let rows = snapshot::read_rows(&machine.conn(), HARNESS, session).unwrap();
    snapshot::encode(&key(session), version, &rows).bytes
}

/// Append a snapshot to the session's door stream and seal `cut` at its end.
pub(super) fn seal_snapshot(shared: &Shared, cut: &str, session: &str, bytes: &[u8]) {
    let stream = source::session_ref(&key(session));
    let mut door = shared.door.lock().unwrap();
    let all = door.streams.entry(stream.clone()).or_default();
    all.extend_from_slice(bytes);
    let sealed = (all.len(), sha256(all));
    door.sealed.insert((cut.to_owned(), stream), sealed);
}

/// A restore's import of session `s1`.
async fn import(machine: &Machine, cut: &str) -> Result<Value, ErrorBody> {
    machine
        .restore("import", cut, Some(ARCHIVED), &["s1"])
        .await
}

/// A snapshot read at an older store version installs into a current store
/// only while the version's shape digest is this build's; a newer version
/// never does. The older version here is synthetic, below the product
/// table's floor, and listed only for the test.
#[tokio::test]
async fn an_older_store_version_installs_only_with_the_current_shape() {
    let current = formats::WIRE_SCHEMA_VERSION;
    let older = formats::SHAPES[0].0 - 1;
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let rows = a.fingerprint("s1");
    seal_snapshot(&a.shared, RESTORE, "s1", &snapshot_at(&a, "s1", older));
    seal_snapshot(
        &a.shared,
        RESTORE_AGAIN,
        "s1",
        &snapshot_at(&a, "s1", current + 1),
    );
    let incompatible = |refusal: ErrorBody, found: i64| {
        assert_eq!(code(&refusal), "incompatible_version");
        assert_eq!(
            refusal.detail,
            Some(json!({"found": formats::format(found), "required": formats::format(current)})),
            "{}",
            refusal.message
        );
    };

    // The product table does not list a version below its floor.
    let c = Machine::new(&a.shared);
    incompatible(import(&c, RESTORE).await.unwrap_err(), older);
    assert_eq!(
        code(&c.diverged(RESTORE, &["s1"]).await.unwrap_err()),
        "incompatible_version"
    );

    let other = Machine::new(&a.shared);
    {
        let _shapes = TestShapes::set(vec![(older, "other shape"), (current, "shape")]);
        incompatible(import(&other, RESTORE).await.unwrap_err(), older);
    }

    let newer = Machine::new(&a.shared);
    {
        let _shapes = TestShapes::set(vec![(current, "shape"), (current + 1, "shape")]);
        incompatible(
            import(&newer, RESTORE_AGAIN).await.unwrap_err(),
            current + 1,
        );
    }

    let same = Machine::new(&a.shared);
    {
        let _shapes = TestShapes::set(vec![(older, "shape"), (current, "shape")]);
        assert_eq!(same.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
        import(&same, RESTORE).await.unwrap();
    }
    same.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(same.fingerprint("s1"), rows);
    assert_eq!(facts(&same.conn(), "pub-s1"), [waiting(0), applied(1)]);
}

/// Every older store version `describe` lists as readable has a recorded
/// snapshot of that version, which installs into a current store. The
/// test makes an added entry without its recording fail. The fixture README
/// records the source build and how to reproduce the schema-116 witness.
#[tokio::test]
async fn every_older_readable_version_has_a_recorded_snapshot_that_installs() {
    let current = formats::WIRE_SCHEMA_VERSION;
    let older: Vec<i64> = formats::SHAPES
        .iter()
        .map(|(version, _)| *version)
        .filter(|version| *version < current && formats::readable(*version))
        .collect();
    let reads = formats::formats(&["pi-session".to_owned()]).reads;
    assert_eq!(reads.len(), older.len() + 1);
    let folder = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/agent-data-snapshot-versions");
    for version in older {
        let file = folder.join(format!("context-db-{version}.snapshot"));
        let bytes = std::fs::read(&file).unwrap_or_else(|error| {
            panic!(
                "describe reads store version {version} but {} is missing ({error})",
                file.display()
            )
        });
        let header = snapshot::decode(&bytes).unwrap().header;
        assert_eq!(header.schema_version, version);
        let (a, c) = machines(&[header.session.as_str()]);
        let session = header.session.clone();
        if version == 116 {
            crate::upkeep::cjk_reindex::run(&c.db).unwrap();
        }
        a.shared.bindings.lock().unwrap().get_mut(&session).unwrap()["runner"] =
            json!(header.runner);
        seal_snapshot(&a.shared, RESTORE, &session, &bytes);
        c.restore("import", RESTORE, None, &[session.as_str()])
            .await
            .unwrap();
        c.restore("activate", RESTORE, None, &[session.as_str()])
            .await
            .unwrap();
        if version == 116 {
            use cortexkit_role_compaction::{
                part::{Part, PartBody},
                read::{Entry, Role},
            };

            // Search rows are machine-local. After restoring the older
            // archive, the ordinary writer indexes the runner's original text.
            let mut conn = c.conn();
            assert!(!header.rows.contains_key("message_history_fts"));
            assert!(crate::search::messages::app_page(
                &conn,
                &crate::storage_name::StorageId::own(&session),
                "中文",
                0,
                10
            )
            .is_empty());
            let entry = Entry::new(
                1,
                "cjk-witness",
                Role::User,
                1,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "a中文b".into(),
                    },
                )],
            );
            crate::search::messages::index(&mut conn, &header.harness, &session, &[entry]).unwrap();
            let hits = crate::search::messages::app_page(
                &conn,
                &crate::storage_name::StorageId::own(&session),
                "中文",
                0,
                10,
            );
            assert!(hits.iter().any(|hit| hit.content == "a中文b"), "{hits:?}");
        }
    }
}

/// An archive is not installed over a name that a harness switch left: the
/// rows under it belong to the chat that went on.
#[tokio::test]
async fn a_restore_leaves_the_rows_of_a_chat_that_went_on_from_the_name() {
    use crate::storage_name::{set, StorageName};
    let (a, c) = machines(&["s1"]);
    seal_archived_chat(&a);
    let went_on = ("broca", "went-on");
    set(&c.conn(), went_on, &StorageName::own(HARNESS, "s1")).unwrap();
    super::seed_index(&c.conn(), went_on, (HARNESS, "s1"), 7);
    let refused = c
        .restore("import", RESTORE, None, &["s1"])
        .await
        .unwrap_err();
    assert_eq!(
        refused.detail,
        Some(json!({"reason": "sealed_history_not_carried"}))
    );
    assert_eq!(super::index_rows(&c.conn(), "s1"), [1; 4]);
    c.conn()
        .execute("DELETE FROM chat_storage_names", [])
        .unwrap();
    c.restore("import", RESTORE, None, &["s1"]).await.unwrap();
}

/// A chat that switched harness is archived and comes back, and goes on with
/// the message index that this computer kept under the chat's earlier name.
/// An older archive over a newer copy replaces that chat's messages, so the
/// restore removes this index where it is, and nothing of another chat.
#[tokio::test]
async fn a_restore_over_a_switched_chat_finds_the_index_under_its_earlier_name() {
    use crate::storage_name::{set, storage_of, StorageName};
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let before = StorageName::own("codex", "before");
    set(&a.conn(), (HARNESS, "s1"), &before).unwrap();
    super::seed_index(&a.conn(), (HARNESS, "s1"), ("codex", "before"), 7);
    super::seed_index(&a.conn(), ("codex", "other"), ("codex", "other"), 8);

    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    for op in ["import", "activate"] {
        a.restore(op, RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
    }
    assert_eq!(super::index_rows(&a.conn(), "before"), [1; 4]);

    a.archive(ARCHIVED_AGAIN, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(super::index_rows(&a.conn(), "before"), [1; 4]);
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(super::index_rows(&a.conn(), "before"), [0; 4]);
    assert_eq!(super::index_rows(&a.conn(), "other"), [1; 4]);
    let left: i64 = a
        .conn()
        .query_row(
            "SELECT (SELECT count(*) FROM session_meta WHERE session_id IN ('s1','before'))
                  + (SELECT count(*) FROM message_history_index WHERE session_id IN ('s1','before'))",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
    assert_eq!(
        storage_of(&a.conn(), HARNESS, "s1")
            .unwrap()
            .map(|name| name.session().to_owned()),
        Some("before".to_owned())
    );
}

/// Seal an archive of the chat `s1`, read from a store of its own.
fn seal_archived_chat(from: &Machine) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let mut conn =
        crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
    seed(&conn, "s1", PROJECT);
    let bytes = snapshot::read(&mut conn, &key("s1")).unwrap().bytes;
    seal_snapshot(&from.shared, RESTORE, "s1", &bytes);
}

#[test]
#[ignore = "records the schema 118 archive fixture when MC_RECORD_CONTEXT_118 is set"]
fn record_context_118_snapshot() {
    let output = std::env::var_os("MC_RECORD_CONTEXT_118").expect("snapshot output path");
    record_context_snapshot(output, 118);
}

#[test]
#[ignore = "records the schema 119 archive fixture when MC_RECORD_CONTEXT_119 is set"]
fn record_context_119_snapshot() {
    let output = std::env::var_os("MC_RECORD_CONTEXT_119").expect("snapshot output path");
    record_context_snapshot(output, 119);
}

#[test]
#[ignore = "records the schema 120 archive fixture when MC_RECORD_CONTEXT_120 is set"]
fn record_context_120_snapshot() {
    let output = std::env::var_os("MC_RECORD_CONTEXT_120").expect("snapshot output path");
    record_context_snapshot(output, 120);
}

#[test]
#[ignore = "records the schema 121 archive fixture when MC_RECORD_CONTEXT_121 is set"]
fn record_context_121_snapshot() {
    let output = std::env::var_os("MC_RECORD_CONTEXT_121").expect("snapshot output path");
    record_context_snapshot(output, 121);
}

#[test]
#[ignore = "records the schema 123 archive fixture when MC_RECORD_CONTEXT_123 is set"]
fn record_context_123_snapshot() {
    let output = std::env::var_os("MC_RECORD_CONTEXT_123").expect("snapshot output path");
    record_context_snapshot(output, 123);
}

#[test]
#[ignore = "records the schema 124 archive fixture when MC_RECORD_CONTEXT_124 is set"]
fn record_context_124_snapshot() {
    let output = std::env::var_os("MC_RECORD_CONTEXT_124").expect("snapshot output path");
    record_context_snapshot(output, 124);
}

fn record_context_snapshot(output: std::ffi::OsString, version: i64) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    crate::context_db::rewind_126_for_tests(&path);
    crate::context_db::rollback_context_125(&path).unwrap();
    if version < 124 {
        crate::context_db::rollback_context_124(&path).unwrap();
    }
    if version < 123 {
        crate::context_db::rollback_context_123(&path).unwrap();
    }
    if version < 122 {
        crate::context_db::rollback_context_122(&path).unwrap();
    }
    if version < 121 {
        crate::context_db::rollback_context_121(&path).unwrap();
    }
    if version < 120 {
        crate::context_db::rollback_context_120(&path).unwrap();
    }
    if version == 118 {
        crate::context_db::rollback_context_119(&path).unwrap();
    }
    let mut conn =
        crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
    seed(&conn, "s1", PROJECT);
    let archive = snapshot::read(&mut conn, &key("s1")).unwrap();
    assert_eq!(
        snapshot::decode(&archive.bytes)
            .unwrap()
            .header
            .schema_version,
        version
    );
    std::fs::write(output, archive.bytes).unwrap();
}

// The journal reader of the build before 0.4.2, copied whole: every type of
// `agent-data/journal.json` as that build declared it. A journal this build
// writes during a restore must decode with it and encode back to the same
// bytes, so a rollback to that build still serves every session.
mod before_source_cut {
    use std::collections::BTreeMap;

    use cortexkit_role_agent_data::refs::Refs;
    use cortexkit_role_agent_data::step::Step;
    use serde::{Deserialize, Serialize};

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Contents {
        pub format: String,
        #[serde(default)]
        pub cuts: BTreeMap<String, Cut>,
        #[serde(default)]
        pub sessions: Vec<SessionEntry>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Cut {
        pub step: Step,
        #[serde(default)]
        pub refs: Option<Refs>,
        #[serde(default)]
        pub receipts: BTreeMap<String, Receipt>,
        #[serde(default)]
        pub snapshots: BTreeMap<String, String>,
        #[serde(default)]
        pub undo_images: BTreeMap<String, String>,
        #[serde(default)]
        pub activate_request: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub prepared: Vec<Prepared>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub imported: Vec<Prepared>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Prepared {
        pub ref_kind: String,
        #[serde(rename = "ref")]
        pub reference: String,
        pub runner: String,
        pub harness: String,
        pub session: String,
        pub session_ref: String,
        pub start: u64,
        pub end: u64,
        pub digest: String,
        pub body: String,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Receipt {
        pub request: String,
        pub reply: String,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct SessionEntry {
        pub runner: String,
        pub harness: String,
        pub session: String,
        #[serde(default)]
        pub moving: Option<Moving>,
        #[serde(default)]
        pub released: Option<Released>,
        #[serde(default)]
        pub baseline: Option<String>,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Moving {
        pub cut: String,
        pub state: MovingState,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum MovingState {
        Frozen,
        Staged,
        Activating,
    }

    /// The archive build's named tombstone: an archive id beside an empty
    /// holder, or a holder with an optional box id.
    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Released {
        pub cut: String,
        pub holder: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub holder_box: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub archive: Option<String>,
    }
}

fn assert_previous_build_reads(machine: &Machine, step: &str) {
    let bytes = machine.journal_bytes();
    let decoded: before_source_cut::Contents =
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!("{step}: the previous build cannot read the journal: {error}")
        });
    assert_eq!(
        String::from_utf8(serde_json::to_vec_pretty(&decoded).unwrap()).unwrap(),
        String::from_utf8(bytes).unwrap(),
        "{step}"
    );
}

/// A restore records `sourceCutId` only inside the request text of its
/// receipts; the journal file's structure is the previous build's, at every
/// step of a restore that activates and of one that is aborted.
#[tokio::test]
async fn the_previous_build_reads_every_journal_a_restore_writes() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    assert_previous_build_reads(&a, "archived");
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_previous_build_reads(&a, "restore staged");
    a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_previous_build_reads(&a, "restore aborted");

    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let lock = hold_store(&a);
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_previous_build_reads(&a, "restore being installed");
    drop(lock);
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_previous_build_reads(&a, "restore activated");
    let record = a.module.journal().contents().unwrap().cuts[RESTORE_AGAIN].clone();
    for op in ["agent_data.import", "agent_data.activate"] {
        let request: Value = serde_json::from_str(&record.receipts[op].request).unwrap();
        assert_eq!(request["sourceCutId"], ARCHIVED, "{op}");
    }
}

/// Every plain-move sample decodes and re-encodes with the same members,
/// including the wire samples without `sourceCutId` and `formats`.
#[test]
fn the_plain_move_samples_read_back_unchanged() {
    use crate::agent_data::sample_files as files;

    let folder = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/mc-agent-data-samples-v5");
    let mut names: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    let read = |name: &str| -> Value {
        let bytes = std::fs::read(folder.join(name)).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            format!("{}\n", serde_json::to_string_pretty(&value).unwrap()).into_bytes(),
            bytes,
            "{name} is not in the recorded presentation"
        );
        value
    };
    let mut samples = files::Samples::default();
    let mut checked = 0;
    for name in &names {
        let Some(stem) = name.strip_suffix("-request.json") else {
            continue;
        };
        let body = read(name);
        let method = body["method"].as_str().unwrap();
        samples.request(stem, method, body["params"].clone());
        let op = method.strip_prefix("agent_data.").unwrap();
        if names.contains(&format!("{stem}-reply.json")) {
            samples.reply(stem, op, &read(&format!("{stem}-reply.json")));
            checked += 1;
        }
        checked += 1;
    }
    for name in &names {
        if let Some(stem) = name.strip_suffix("-refusal.json") {
            samples.refusal(stem, &read(name));
            checked += 1;
        }
    }
    assert_eq!(checked, names.len(), "every sample is read back");
}

/// A retire of an archived chat (closed here by the archive's release, its
/// rows kept until a restore) still deletes it: a chat released from this
/// computer is no longer served here, so the retire does not wait for it as
/// for a move in progress. A restore of that chat afterwards is refused,
/// because the retire has closed its id on this computer, and writes
/// nothing.
#[tokio::test]
async fn a_retired_archived_chat_is_deleted_and_its_restore_is_refused() {
    const AGENT: &str = "agent-retired-archive";
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.conn()
        .execute(
            "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
             VALUES (?1, ?2, 's1', ?3, 'head', 1)",
            rusqlite::params![RUNNER, HARNESS, AGENT],
        )
        .unwrap();
    a.archive(ARCHIVED, &["s1"]).await;
    assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
    let summaries = |machine: &Machine| -> i64 {
        machine
            .conn()
            .query_row(
                "SELECT count(*) FROM compartments WHERE session_id = 's1'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert!(summaries(&a) > 0, "the archive keeps the chat's rows here");

    let retire = crate::retire::Retire::new(
        crate::retire::tests::support_tests::nothing_listed(),
        a.module.retire_host().unwrap(),
    );
    let named = std::collections::BTreeSet::from([AGENT.to_owned()]);
    let done = retire.delete_chat(AGENT, "s1", &named).await.unwrap();
    assert_eq!(done, crate::retire::Done::Deleted);
    assert_eq!(
        crate::retire::rows::decided(&a.conn(), "s1")
            .unwrap()
            .map(|(state, _)| state)
            .as_deref(),
        Some("deleted")
    );
    assert_eq!(summaries(&a), 0);

    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    let before = dump(&a.conn());
    let refused = a
        .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert!(format!("{refused:?}").contains("retired"), "{refused:?}");
    assert_eq!(a.moving("s1"), None);
    assert_eq!(summaries(&a), 0);
    assert_eq!(dump(&a.conn()), before);
}

/// The bytes the archive under `cut` holds for session `session`, as its
/// release left them on the door.
fn archived_bytes(machine: &Machine, cut: &str, session: &str) -> Vec<u8> {
    let stream = source::session_ref(&key(session));
    let door = machine.shared.door.lock().unwrap();
    let (end, _) = door.sealed[&(cut.to_owned(), stream.clone())].clone();
    door.streams[&stream][..end].to_vec()
}

/// What a chat left in a store after an install, to compare two installs:
/// its carried rows, its rows in the message search index, and its state in
/// `sessions.db`.
fn installed(machine: &Machine, session: &str) -> (snapshot::Fingerprint, Vec<String>, Value) {
    let conn = machine.conn();
    let mut statement = conn
        .prepare("SELECT * FROM message_history_fts WHERE session_id = ?1")
        .unwrap();
    let width = statement.column_count();
    let mut search: Vec<String> = statement
        .query_map([session], |row| {
            (0..width)
                .map(|index| row.get::<_, rusqlite::types::Value>(index))
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap()
        .map(|row| format!("{:?}", row.unwrap()))
        .collect();
    search.sort();
    let state = crate::agent_data::Host::state_rows(&machine.module, &key(session)).unwrap();
    (machine.fingerprint(session), search, state)
}

/// Import and activate the snapshot `bytes` into a computer that never held
/// its chat, as a restore from a file does.
async fn install_into_new(bytes: &[u8]) -> Machine {
    let header = snapshot::decode(bytes).unwrap().header;
    let (a, c) = machines(&[header.session.as_str()]);
    seal_snapshot(&a.shared, RESTORE, &header.session, bytes);
    c.restore("import", RESTORE, None, &[header.session.as_str()])
        .await
        .unwrap();
    c.restore("activate", RESTORE, None, &[header.session.as_str()])
        .await
        .unwrap();
    c
}

/// An archive the build before migration 114 wrote (store 113, recorded from
/// that build in `testdata/agent-data-snapshot-versions`) installs here and
/// leaves its chat as an archive of the same chat written by this build
/// does: the same rows, search text and state.
#[tokio::test]
async fn an_archive_written_at_store_113_installs_as_one_written_at_114() {
    let recorded = std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/agent-data-snapshot-versions/context-db-113.snapshot"),
    )
    .unwrap();
    assert_eq!(
        snapshot::decode(&recorded).unwrap().header.schema_version,
        113
    );
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    let written = archived_bytes(&a, ARCHIVED, "s1");
    assert_eq!(
        snapshot::decode(&written).unwrap().header.schema_version,
        formats::WIRE_SCHEMA_VERSION
    );

    let from_113 = install_into_new(&recorded).await;
    let from_114 = install_into_new(&written).await;
    assert_eq!(installed(&from_113, "s1"), installed(&from_114, "s1"));
    assert!(
        !installed(&from_113, "s1").1.is_empty() || !installed(&from_113, "s1").2.is_null(),
        "the compared chat holds search text or state"
    );
}

/// After a rollback to the build before migration 114, an archive this build
/// wrote names store 114, which that build does not list: like any build
/// given a snapshot of a store version newer than its own, it refuses the
/// import with `incompatible_version` before installing anything. Chats
/// archived while 114 ran cannot be restored on 113 until the module is
/// updated again.
#[tokio::test]
async fn an_archive_of_a_newer_store_version_is_refused_before_anything_is_installed() {
    let current = formats::WIRE_SCHEMA_VERSION;
    let (a, c) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    seal_snapshot(
        &a.shared,
        RESTORE,
        "s1",
        &snapshot_at(&a, "s1", current + 1),
    );
    let before = dump(&c.conn());
    let refused = c
        .restore("import", RESTORE, None, &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refused), "incompatible_version");
    assert_eq!(
        refused.detail,
        Some(json!({"found": formats::format(current + 1), "required": formats::format(current)}))
    );
    assert_eq!(c.moving("s1"), None);
    assert_eq!(dump(&c.conn()), before);
}
