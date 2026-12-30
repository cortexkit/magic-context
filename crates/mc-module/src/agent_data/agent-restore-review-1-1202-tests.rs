//! Restore safety checks against synthetic closed copies and store schemas.

use super::crash_tests::stopped_at;
use super::restore::{
    dump, restore_file, restore_params, seal_snapshot, snapshot_at, ARCHIVED, RESTORE,
    RESTORE_AGAIN,
};
use super::*;

#[path = "r2_interleavings.rs"]
mod interleavings;
#[path = "r3_review.rs"]
mod r3_review;
use crate::agent_data::crash::{self, Mode, Plan};
use crate::agent_data::formats::{self, TestShapes};
use crate::context_db::SCHEMA_VERSION;
use cortexkit_role_agent_data::errors::DriverAction;

async fn reboot_machine(machine: Machine, agent_data: bool) -> Machine {
    machine.reboot(agent_data).await
}

const ARCHIVED_SECOND: &str = "8e4b0d3f6c9e52a7b1d4fac8e3a95b26";
const UNRELATED_SOURCE: &str = "c3d4e5f60718293a4b5c6d7e8f90a1b2";
const RESTORE_THIRD: &str = "e5f60718293a4b5c6d7e8f90a1b2c3d4";

/// Exact 0.4.0 CutRequest decoder (before sourceCutId existed) to prove rollback
/// request decoding behaviour on the wire.
mod contract_0_4_0 {
    use cortexkit_role_agent_data::errors::{ErrorBody, RefusalCode};
    use cortexkit_role_agent_data::refs::{CutId, Refs};
    use cortexkit_role_agent_data::Op;
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    #[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct CutRequest040 {
        pub refs: Refs,
        #[serde(rename = "cutId")]
        pub cut_id: CutId,
    }

    pub fn decode_cut_op(method: &str, params: &Value) -> Result<CutRequest040, ErrorBody> {
        let _op = Op::from_method(method)
            .ok_or_else(|| ErrorBody::new(RefusalCode::InvalidRequest, "unknown op"))?;
        serde_json::from_value(params.clone())
            .map_err(|err| ErrorBody::new(RefusalCode::InvalidRequest, err.to_string()))
    }
}

/// Exact journal reader of the build before 0.4.2.
mod journal_0_4_0 {
    use std::collections::BTreeMap;

    use cortexkit_role_agent_data::refs::Refs;
    use cortexkit_role_agent_data::release::ArchiveId;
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

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct Released {
        pub cut: String,
        pub holder: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub holder_box: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub archive: Option<ArchiveId>,
    }
}

fn assert_journal_0_4_0_compatible(machine: &Machine, label: &str) {
    let path = journal_file::path(&machine.db);
    let bytes = std::fs::read(&path).unwrap();
    let decoded: journal_0_4_0::Contents = serde_json::from_slice(&bytes)
        .unwrap_or_else(|err| panic!("{label}: 0.4.0 struct failed to parse journal: {err}"));
    assert_eq!(
        String::from_utf8(serde_json::to_vec_pretty(&decoded).unwrap()).unwrap(),
        String::from_utf8(bytes.clone()).unwrap(),
        "{label}: round-trip mismatch"
    );
    let reloaded = Journal::load(path);
    assert!(
        reloaded.contents().is_some(),
        "{label}: Journal::load failed"
    );
    assert_eq!(
        reloaded.gate().check(&key("unrelated-live-session")),
        Ok(()),
        "{label}: unrelated chat was gated"
    );
}

fn stores_and_journal(m: &Machine) -> (Vec<String>, Vec<String>, Vec<u8>) {
    (
        dump(&m.conn()),
        dump(&Connection::open(m.dir.path().join("sessions.db")).unwrap()),
        m.journal_bytes(),
    )
}

/// A tightened CHECK must alter the shape, and when the snapshot passes
/// the version check anyway the trial must refuse it before staging.
#[tokio::test]
async fn audit_q1_check_constraint_migration_passes_shape_digest_and_wedges_activate_after_deleting_rows(
) {
    let current = i64::from(SCHEMA_VERSION);
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    // Archive on `b` as well so `b` holds hidden rows that activate must preserve on failure.
    seed(&b.conn(), "s1", PROJECT);
    b.conn()
        .execute(
            "UPDATE notes SET status = 'dismissed' WHERE session_id = 's1'",
            [],
        )
        .unwrap();
    b.archive(ARCHIVED_SECOND, &["s1"]).await;
    assert_eq!(b.fingerprint("s1").rows, 8);

    // Older archive `a` has `notes.status = 'active'`.
    let old_snapshot = snapshot_at(&a, "s1", current - 1);
    seal_snapshot(&a.shared, RESTORE, "s1", &old_snapshot);

    // Simulate a migration on `b` that rebuilds `notes` with identical columns, types,
    // defaults, not-null flags, PK, and indexes, adding `CHECK (status IN ('pending', 'dismissed'))`.
    let digest_before = formats::shape_digest(&b.conn()).unwrap();
    let create_sql: String = b
        .conn()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'notes'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let rebuilt_sql = create_sql
        .replacen("CREATE TABLE notes", "CREATE TABLE notes_rebuilt", 1)
        .trim_end_matches(')')
        .to_owned()
        + ", CHECK (status IN ('pending', 'dismissed')))";
    b.conn()
        .execute_batch(&format!(
            "PRAGMA foreign_keys = OFF;
             {rebuilt_sql};
             INSERT INTO notes_rebuilt SELECT * FROM notes;
             DROP TABLE notes;
             ALTER TABLE notes_rebuilt RENAME TO notes;
             CREATE INDEX idx_notes_session_status ON notes(session_id, status);
             CREATE INDEX idx_notes_project_status ON notes(project_path, status);
             CREATE INDEX idx_notes_type_status ON notes(type, status);
             CREATE INDEX idx_notes_smart_checks_due
                 ON notes(project_path, check_status, check_next_due_at)
                 WHERE type = 'smart' AND status = 'pending';
             CREATE INDEX idx_notes_smart_checks_liveness
                 ON notes(project_path, check_false_since_at, check_last_liveness_at)
                 WHERE type = 'smart' AND status = 'pending';"
        ))
        .unwrap();
    let digest_after = formats::shape_digest(&b.conn()).unwrap();
    assert_ne!(
        digest_after, digest_before,
        "shape_digest must see CHECK constraints"
    );

    let leaked: &'static str = Box::leak(digest_after.into_boxed_str());
    let before = stores_and_journal(&b);
    let err = {
        let _shapes = TestShapes::set(vec![(current - 1, leaked), (current, leaked)]);
        assert_eq!(b.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
        b.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap_err()
    };
    assert_eq!(code(&err), "incompatible_version", "{err:?}");
    assert!(
        err.message.contains("CHECK constraint failed"),
        "unexpected error: {}",
        err.message
    );

    assert_eq!(stores_and_journal(&b), before);
    assert!(!source::cut_folder(&b.db, RESTORE).exists());
    assert_eq!(b.status(RESTORE).await, "none");
    assert_eq!(b.moving("s1"), None);
    assert_eq!(b.gate("s1"), Err(SESSION_MOVED));
}

#[tokio::test]
async fn a_constraint_changed_after_import_refuses_activate_without_changing_the_stores_or_journal()
{
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.conn()
        .execute_batch(
            "CREATE TRIGGER reject_active_note BEFORE INSERT ON notes
        WHEN NEW.status = 'active' BEGIN SELECT RAISE(ABORT, 'active note constraint'); END;",
        )
        .unwrap();
    let before = stores_and_journal(&a);
    let refusal = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refusal), "participant_failed", "{refusal:?}");
    assert_eq!(
        cortexkit_role_agent_data::errors::driver_action_for(
            cortexkit_role_agent_data::Op::Activate,
            &refusal.code
        ),
        DriverAction::TerminalForStep
    );
    let reason = refusal
        .detail
        .as_ref()
        .and_then(|detail| detail["reason"].as_str())
        .unwrap();
    assert!(
        reason.contains("changed since import")
            && reason.contains("insert/notes")
            && reason.contains("active note constraint"),
        "{refusal:?}"
    );
    assert_eq!(stores_and_journal(&a), before);
    a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
}

/// Partial predicates, triggers, and foreign keys all affect the carried
/// shape, and a live constraint is enforced independently of the digest.
#[tokio::test]
async fn audit_q1_partial_unique_index_trigger_and_fk_leave_shape_digest_unchanged() {
    let current = i64::from(SCHEMA_VERSION);
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    // Add a second active session note on `a`.
    a.conn()
        .execute(
            "INSERT INTO notes(type, status, content, session_id, project_path, created_at, updated_at, harness)
             VALUES ('session', 'active', 'second note', 's1', ?1, 2, 2, ?2)",
            params![PROJECT, HARNESS],
        )
        .unwrap();

    // Both `a` and `b` have a partial unique index on `notes(session_id)`, but with different WHERE predicates!
    a.conn()
        .execute_batch(
            "CREATE UNIQUE INDEX idx_notes_partial_test ON notes(session_id) WHERE status = 'pending';",
        )
        .unwrap();
    b.conn()
        .execute_batch(
            "CREATE UNIQUE INDEX idx_notes_partial_test ON notes(session_id) WHERE status IN ('active', 'pending');",
        )
        .unwrap();
    let digest_a = formats::shape_digest(&a.conn()).unwrap();
    let digest_b = formats::shape_digest(&b.conn()).unwrap();
    assert_ne!(
        digest_a, digest_b,
        "shape_digest must see partial unique index WHERE predicates"
    );

    seal_snapshot(
        &a.shared,
        RESTORE,
        "s1",
        &snapshot_at(&a, "s1", current - 1),
    );
    let leaked: &'static str = Box::leak(digest_b.into_boxed_str());
    let err = {
        let _shapes = TestShapes::set(vec![(current - 1, leaked), (current, leaked)]);
        b.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap_err()
    };
    assert_eq!(code(&err), "incompatible_version", "{err:?}");
    assert!(
        err.message.contains("UNIQUE constraint failed"),
        "{}",
        err.message
    );
    assert_eq!(b.moving("s1"), None);

    // Neither trigger nor foreign-key changes can keep the earlier digest.
    let base_conn = ContextDb::fresh_in_memory();
    let base_digest = formats::shape_digest(&base_conn).unwrap();
    base_conn
        .execute_batch(
            "CREATE TRIGGER reject_legacy_note BEFORE INSERT ON notes
             WHEN NEW.policy_version < 2
             BEGIN SELECT RAISE(ABORT, 'legacy policy_version rejected'); END;",
        )
        .unwrap();
    assert_ne!(
        formats::shape_digest(&base_conn).unwrap(),
        base_digest,
        "shape_digest must see triggers on carried tables"
    );

    // Foreign key added to `session_projects(project_path)` referencing `project_state(project_path)`:
    let fk_conn = ContextDb::fresh_in_memory();
    fk_conn
        .execute_batch(
            "DROP TABLE session_projects;
             CREATE TABLE session_projects (
               session_id TEXT NOT NULL,
               harness TEXT NOT NULL DEFAULT 'opencode',
               project_path TEXT NOT NULL REFERENCES project_state(project_path),
               updated_at INTEGER NOT NULL,
               PRIMARY KEY(session_id, harness)
             );",
        )
        .unwrap();
    assert_ne!(
        formats::shape_digest(&fk_conn).unwrap(),
        base_digest,
        "shape_digest must see FOREIGN KEY constraints on carried tables"
    );
}

/// Leaving the first entry alone does not permit a silent floor raise.
#[test]
fn audit_q1_appending_new_digest_drops_older_reads_while_floor_first_entry_stays_old() {
    let current = i64::from(SCHEMA_VERSION);
    let _shapes = TestShapes::set(vec![(current - 1, "old-digest"), (current, "new-digest")]);
    // `SHAPES.first()`-style check still sees `current - 1` as first entry,
    // yet `readable(current - 1)` is false and `formats.reads` omits `current - 1`!
    assert!(!formats::readable(current - 1));
    assert!(formats::readable(current));
    let declared = formats::formats(&["pi-session".to_owned()]);
    assert_eq!(declared.reads, vec![formats::format(current)]);
    assert!(!formats::all_versions_since_floor_are_readable(
        &[(113, "old"), (114, "new")],
        114
    ));
    assert!(formats::all_versions_since_floor_are_readable(
        &[(113, "same"), (114, "same")],
        114
    ));
}

/// A publication decided between archives belongs to this chat; it does
/// not make the older archive a fork and may be waiting again afterwards.
#[tokio::test]
async fn audit_q2_older_archive_over_newer_refuses_after_turn_two_decides_waiting_fact() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();

    // Normal operation after first restore: turn_two decides pub-s1's waiting fact 0,
    // and the user edits a note before archiving a second time.
    a.conn()
        .execute_batch(
            "UPDATE memory_pending_facts
                SET state = 'applied', reserved_stage_key = NULL
              WHERE publication_id = 'pub-s1' AND fact_index = 0;
             UPDATE notes SET content = 'after turn two' WHERE session_id = 's1';",
        )
        .unwrap();
    a.archive(ARCHIVED_SECOND, &["s1"]).await;

    // Now restore the older archive `ARCHIVED` over `ARCHIVED_SECOND`:
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    assert_eq!(
        a.diverged(RESTORE_AGAIN, &["s1"]).await.unwrap(),
        ["at_cut"]
    );
    a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(count(&a.conn(), "SELECT COUNT(*) FROM memory_pending_facts WHERE publication_id='pub-s1' AND fact_index=0 AND state='retryable'"), 1);
}

/// An older archive replaces the closed transcript and carried data, not
/// this machine's audit records or the shared revision counter.
#[tokio::test]
async fn audit_q2_older_archive_over_newer_leaves_decided_publications_and_newer_fts_rows() {
    use cortexkit_role_compaction::part::{Part, PartBody};
    use cortexkit_role_compaction::read::{Entry, Role};

    let msg = |ordinal: u64, mid: &str, text: &str| {
        Entry::new(
            ordinal,
            mid,
            Role::User,
            1000 + ordinal,
            vec![Part::new("p", PartBody::Text { text: text.into() })],
        )
    };

    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    publication(&a.conn(), "decided-before-archive", "s1", PROJECT);
    fact(&a.conn(), "decided-before-archive", 0, "applied", None);
    // Seed compartments: leave only compartment 1 covering ordinals 1..=2 (`end_message = 2`).
    a.conn()
        .execute("DELETE FROM compartments WHERE sequence = 2", [])
        .unwrap();
    a.conn()
        .execute(
            "UPDATE compartments SET start_message = 1, end_message = 2, content = 'older summary' WHERE sequence = 1",
            [],
        )
        .unwrap();
    crate::search::messages::index(
        &mut a.conn(),
        HARNESS,
        "s1",
        &[
            msg(1, "m1", "first message"),
            msg(2, "m2-a1", "original archive alpha text"),
        ],
    )
    .unwrap();

    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(
        crate::search::messages::app_page(
            &a.conn(),
            &crate::storage_name::StorageId::own("s1"),
            "alpha",
            0,
            10
        )
        .len(),
        1,
        "same-lineage restore keeps the search rows"
    );
    assert_eq!(
        facts(&a.conn(), "decided-before-archive"),
        [applied(0)],
        "same-lineage restore keeps decisions that were not carried"
    );

    // Between the first and second archives:
    // 1. Ordinal 2 was reverted/rewritten on branch B, and contiguous ordinal 3 was appended.
    crate::search::messages::forget_from(&mut a.conn(), HARNESS, "s1", 2).unwrap();
    crate::search::messages::index(
        &mut a.conn(),
        HARNESS,
        "s1",
        &[
            msg(2, "m2-a2", "discarded branch bravo text"),
            msg(3, "m3-a2", "future charlie text"),
        ],
    )
    .unwrap();
    // 2. A new publication `pub-s1-later` committed and its fact was applied in turn_two,
    //    leaving rows in MOVED and NOT_MOVED tables.
    publication(&a.conn(), "pub-s1-later", "s1", PROJECT);
    fact(&a.conn(), "pub-s1-later", 0, "applied", None);
    publication(&a.conn(), "pub-s1-waiting", "s1", PROJECT);
    fact(&a.conn(), "pub-s1-waiting", 0, "retryable", None);
    a.conn().execute_batch("INSERT INTO memory_stage_attempts
       (stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
       VALUES ('later turn two','git:proj','pub-s1-waiting',2,'turn_two','s1','pi','ck-mc','replied','{}',1);").unwrap();
    a.conn().execute_batch("INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
      VALUES ('pub-s1-waiting','s1',2,2,'user','[]','discarded');
      INSERT INTO memory_fact_block_links(fact_id,block_id)
      SELECT f.id,b.id FROM memory_pending_facts f JOIN memory_fact_blocks b USING (publication_id)
      WHERE f.publication_id='pub-s1-waiting';").unwrap();
    let replaced_fact: i64 = a
        .conn()
        .query_row(
            "SELECT id FROM memory_pending_facts WHERE publication_id='pub-s1-waiting'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    a.conn()
        .execute_batch(&format!(
            "INSERT INTO memory_decision_receipts(decision_key, project_path, fact_id, receipt_json, resolved_at)
             VALUES ('dec-later', '{PROJECT}', 999, '{{}}', 200);
             INSERT INTO historian_runs(session_id, harness, run_kind, status, created_at)
             VALUES ('s1', '{HARNESS}', 'incremental', 'published', 200);
             UPDATE memory_pending_facts SET state = 'applied' WHERE publication_id = 'pub-s1';
             UPDATE notes SET content = 'newer note' WHERE session_id = 's1';
             UPDATE compartments SET content = 'newer summary' WHERE session_id = 's1';"
        ))
        .unwrap();
    seed_discarded_state(&a.conn());
    use crate::agent_data::moved::{Install, NOT_MOVED};
    let discarded: Vec<_> = NOT_MOVED
        .iter()
        .filter(|entry| matches!(entry.install, Install::DeletedOnOtherLineage(..)))
        .collect();
    for entry in &discarded {
        assert!(
            count(
                &a.conn(),
                &format!(
                    "SELECT count(*) FROM {} WHERE session_id = 's1'",
                    entry.name
                )
            ) > 0,
            "fixture did not seed {}",
            entry.name
        );
    }
    let read_version = || {
        a.conn().query_row("SELECT generation, version FROM compartment_history_versions WHERE session_id='s1'", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).unwrap()
    };
    let newer = read_version();

    a.archive(ARCHIVED_SECOND, &["s1"]).await;

    // Restore the older archive over the newer closed copy.
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    assert_eq!(
        a.diverged(RESTORE_AGAIN, &["s1"]).await.unwrap(),
        ["at_cut"]
    );
    a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();

    // Both decided and waiting publications from the other timeline go.
    assert_eq!(
        count(
            &a.conn(),
            "SELECT COUNT(*) FROM memory_publications WHERE publication_id IN ('pub-s1-later','pub-s1-waiting','decided-before-archive')"
        ),
        0
    );
    for table in [
        "memory_pending_facts",
        "memory_stage_attempts",
        "memory_fact_blocks",
    ] {
        assert_eq!(count(&a.conn(), &format!("SELECT count(*) FROM {table} WHERE publication_id IN ('pub-s1-later','pub-s1-waiting','decided-before-archive')")), 0, "{table}");
    }
    assert_eq!(
        count(
            &a.conn(),
            &format!("SELECT count(*) FROM memory_fact_block_links WHERE fact_id={replaced_fact}")
        ),
        0
    );
    assert_eq!(
        count(
            &a.conn(),
            "SELECT COUNT(*) FROM historian_runs WHERE session_id = 's1'"
        ),
        1
    );
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM memory_decision_receipts WHERE decision_key = 'dec-later'"
        ),
        1
    );
    assert_eq!(count(&a.conn(), "SELECT count(*) FROM compartments WHERE session_id = 's1' AND content = 'older summary'"), 1);
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM notes WHERE session_id = 's1' AND content <> 'newer note'"
        ),
        1
    );
    assert_eq!(facts(&a.conn(), "pub-s1"), [waiting(0), applied(1)]);
    let older = read_version();
    assert_eq!(
        older.0, newer.0,
        "the shared revision does not reset its generation"
    );
    assert!(
        older.1 > newer.1,
        "a reader keyed by generation and revision cannot reuse the newer summary"
    );
    for entry in &discarded {
        assert_eq!(
            count(
                &a.conn(),
                &format!(
                    "SELECT count(*) FROM {} WHERE session_id = 's1'",
                    entry.name
                )
            ),
            0,
            "{} survived replacement",
            entry.name
        );
    }
    let search = |word| {
        crate::search::messages::app_page(
            &a.conn(),
            &crate::storage_name::StorageId::own("s1"),
            word,
            0,
            10,
        )
        .len()
    };
    assert_eq!(search("bravo"), 0);
    assert_eq!(search("charlie"), 0);
    assert_eq!(search("alpha"), 0);

    // Setup supplies the loaded tail (starting at ordinal 3). With the old
    // watermark gone, the actual indexer asks the runner for ordinals 1–2.
    let entries = vec![
        msg(1, "m1", "first message"),
        msg(2, "m2-a1", "original archive alpha text"),
    ];
    let newest = entries.last().map(|e| {
        cortexkit_role_compaction::read::Cursor::new(e.ordinal, e.mid.clone(), e.digest.clone())
    });
    *a.shared.transcript.lock().unwrap() = entries;
    let search_worker = a.module.inner.search.as_ref().unwrap();
    let session = key("s1");
    search_worker.mark(
        &session,
        crate::search::background::Mark {
            limits: crate::reads::Limits::default(),
            read_wait: Default::default(),
            newest,
            from: None,
            reconcile: Some(3),
            named_changes: Vec::new(),
            base: 3,
            entries: Arc::default(),
            is_subagent: false,
        },
    );
    search_worker.idle(&session).await.unwrap();
    assert_eq!(search("alpha"), 1);
    assert_eq!(search("bravo"), 0);
    assert_eq!(search("charlie"), 0);
}

fn seed_discarded_state(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO compartment_state_lease(session_id,holder_id,acquired_at,expires_at) VALUES ('s1','later',1,2);
         INSERT INTO compression_depth(session_id,harness,message_ordinal,depth) VALUES ('s1','pi',2,1);
         INSERT INTO host_runner_entries(session_id,harness,lineage_id,ordinal,message_id,ingest_json,hook_json,op_version,ingested,created_at)
           VALUES ('s1','pi','later',2,'m2-a2','{}','{}',1,1,1);
         INSERT INTO host_runner_ids(session_id,harness,lineage_id,message_id) VALUES ('s1','pi','later','m2-a2');
         INSERT INTO host_runner_state(session_id,harness,lineage_id,ancestry_json,next_ordinal,cursor,served_through_ordinal,unserved_json)
           VALUES ('s1','pi','later','[]',3,2,2,'[]');
         INSERT INTO host_runner_views(session_id,harness,lineage_id,compaction_id,version,range_from,range_to,replacement_json,state,applied_at)
           VALUES ('s1','pi','later','discarded',1,1,2,'{}','applied',1);
         INSERT INTO lkg_served_markers(session_id,served_capture_id,full_coverage,slot_state) VALUES ('s1',1,1,'{}');
         INSERT INTO lkg_slot_chunks(session_id,chunk,hash,body) VALUES ('s1',1,'later','discarded');
         INSERT INTO lkg_slots(session_id,json_prefix_chars,json_prefix_chunks,json_prefix_hash,input_id_seq,input_content_digests,last_input_message_id,captured_at)
           VALUES ('s1',1,1,'later','[]','[]','m2-a2',1);
         INSERT INTO m0_mutation_log(session_id,mutation_type,queued_at) VALUES ('s1','compartment_delete',1);
         INSERT INTO memory_agent_fragments(session_id,harness,project_path,operation_key,memory_ids_json,lines,visible_texts_json,created_at)
           VALUES ('s1','pi','git:proj','later','[]','discarded','[]',1);
         INSERT INTO memory_applied_rows(session_id,harness,project_path,memory_id,applied_revision,projected_text,projected_metadata_json)
           VALUES ('s1','pi','git:proj',1,1,'discarded','{}');
         INSERT INTO memory_applied_snapshots(session_id,harness,project_path,generation,m0_sha256,hard_memory_block,fragment_watermark,committed_fragments_json)
           VALUES ('s1','pi','git:proj',1,'later','discarded',1,'[]');
         INSERT INTO memory_check_attempts(check_key,decision_key,session_id,harness,kind,operand_ids_json,input_hash,request_profile_hash,request_json,state,started_at)
           VALUES ('check-later','dec-later','s1','pi','merge','[]','later','later','{}','replied',1);
         INSERT INTO pending_ops(session_id,harness,tag_id,operation) VALUES ('s1','pi',2,'drop');
         INSERT INTO pending_session_cleanup(session_id,harness,requested_at) VALUES ('s1','pi',1);
         INSERT INTO plugin_messages(direction,type,session_id,created_at) VALUES ('server_to_tui','old','s1',1);
         INSERT INTO recomp_compartments(session_id,harness,sequence,start_message,end_message,title,content,pass_number,created_at)
           VALUES ('s1','pi',1,1,2,'later','discarded',1,1);
         INSERT INTO recomp_facts(session_id,harness,category,content,pass_number,created_at) VALUES ('s1','pi','Decisions','discarded',1,1);
         INSERT INTO session_meta(session_id,harness,last_response_time) VALUES ('s1','pi',999999);
         INSERT INTO session_meta_chunks(session_id,column_name,chunk) VALUES ('s1','test','discarded');
         INSERT INTO session_render_cache(session_id,cache_key) VALUES ('s1','later');
         INSERT INTO session_replay_decisions(session_id,message_id,decision) VALUES ('s1','m2-a2','discarded');
         INSERT INTO source_contents(session_id,harness,tag_id,content) VALUES ('s1','pi',2,'discarded');
         INSERT INTO tags(session_id,harness,message_id,tag_number) VALUES ('s1','pi','m2-a2',2);
         INSERT INTO temporal_decisions(session_id,message_id) VALUES ('s1','m2-a2');
         INSERT INTO tool_owner_backfill_state(session_id,status) VALUES ('s1','completed');"
    ).unwrap();
}

/// A competing restore owns the chat once its journal edit commits, even
/// if another cut started staging first.
#[tokio::test]
async fn audit_q2_concurrent_interleaved_restores_and_move_clobber_journal_moving_state() {
    // Part 1: Two restores interleaved on the same archived chat.
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");

    let plan = Plan::at("import staged", 0, Mode::Pause);
    let (first_import, second_import) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            let res = a
                .restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
                .await;
            plan.go_on();
            res
        }
    );
    assert_eq!(code(&first_import.unwrap_err()), "invalid_state");
    second_import.unwrap();
    assert_eq!(a.status(RESTORE).await, "none");
    assert_eq!(a.status(RESTORE_AGAIN).await, "imported");
    assert_eq!(
        a.moving("s1"),
        Some((RESTORE_AGAIN.into(), MovingState::Staged))
    );
    assert!(!source::cut_folder(&a.db, RESTORE).exists());
    assert!(source::cut_folder(&a.db, RESTORE_AGAIN).exists());
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(a.gate("s1"), Ok(()));
}

#[tokio::test]
async fn an_outgoing_plain_move_keeps_its_freeze_against_a_staging_import() {
    let (m, _) = machines(&["s1"]);
    seed(&m.conn(), "s1", PROJECT);
    m.archive(ARCHIVED, &["s1"]).await;
    restore_file(&m.shared, ARCHIVED, RESTORE, "s1");
    m.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    m.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(m.gate("s1"), Ok(()));

    // `s1` is now live at baseline, with no active worker yet.
    restore_file(&m.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    let plan = Plan::at("import staged", 0, Mode::Pause);
    let (restore_res, ()) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            m.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            // Outgoing move `CUT` prepares and exports while `RESTORE_AGAIN` is paused before journal write:
            m.send_out(CUT, &["s1"]).await;
            assert_eq!(m.moving("s1"), Some((CUT.into(), MovingState::Frozen)));
            plan.go_on();
        }
    );
    assert_eq!(code(&restore_res.unwrap_err()), "invalid_state");
    assert_eq!(m.moving("s1"), Some((CUT.into(), MovingState::Frozen)));
    assert_eq!(m.status(RESTORE_AGAIN).await, "none");
    assert!(!source::cut_folder(&m.db, RESTORE_AGAIN).exists());
    m.call(
        "agent_data.release",
        json!({"refs": refs(&["s1"]), "cutId": CUT, "holder": "mac-b"}),
    )
    .await
    .unwrap();
    assert_eq!(m.gate("s1"), Err(SESSION_MOVED));
    assert_eq!(facts(&m.conn(), "pub-s1"), [reserved(0, CUT), applied(1)]);
}

#[tokio::test]
async fn import_rechecks_for_a_live_worker_before_it_records_the_hold() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    let before = a.journal_bytes();
    let plan = Plan::at("import staged", 0, Mode::Pause);
    let (reply, ()) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            a.setup("s1").unwrap();
            plan.go_on();
        }
    );
    assert_eq!(code(&reply.unwrap_err()), "busy");
    assert_eq!(a.journal_bytes(), before);
    assert_eq!(a.gate("s1"), Ok(()));
    assert!(!source::cut_folder(&a.db, RESTORE_AGAIN).exists());
}

#[tokio::test]
async fn a_completed_competing_cut_cannot_be_overwritten_by_stale_staging() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    for cut in [RESTORE, RESTORE_AGAIN] {
        restore_file(&a.shared, ARCHIVED, cut, "s1");
    }
    let plan = Plan::at("import staged", 0, Mode::Pause);
    let (loser, completed) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
                .await
                .unwrap();
            a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
                .await
                .unwrap();
            let completed = a.journal_bytes();
            plan.go_on();
            completed
        }
    );
    assert_eq!(code(&loser.unwrap_err()), "invalid_state");
    assert_eq!(a.journal_bytes(), completed);
    assert_eq!(a.gate("s1"), Ok(()));
    assert!(!source::cut_folder(&a.db, RESTORE).exists());
}

/// Fleet join re-keys the closed copy and its project records; the restore
/// sees its content at the cut and installs using the joined id.
#[tokio::test]
async fn audit_q2_hub_join_rekey_mutates_hidden_archived_rows_and_blocks_restore() {
    let old_proj = "pj-0000000000000001";
    let new_proj = "pj-0000000000000002";
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", old_proj);
    a.conn()
        .execute(
            "UPDATE memory_pending_facts SET project_path = ?1",
            [old_proj],
        )
        .unwrap();
    a.conn().execute_batch(&format!(
        "INSERT INTO primer_candidates(project_path,harness,session_id,question,normalized_question,source_message_time,created_at)
          VALUES ('{old_proj}','pi','s1','why?','why?',1,1);
         INSERT INTO memory_decision_receipts(decision_key,project_path,fact_id,receipt_json,resolved_at)
          SELECT 'previous decision','{old_proj}',id,'{{}}',2 FROM memory_pending_facts WHERE fact_index=1;
         INSERT INTO notes(type,status,content,session_id,project_path,created_at,updated_at,harness)
          VALUES ('smart','active','project note','s1','{old_proj}',1,1,'pi');
         INSERT INTO memory_activity_ledger(project_path,publication_id,compartment_id,committed_at)
          SELECT '{old_proj}','pub-s1',MIN(id),1 FROM compartments;"
    )).unwrap();
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    let before = a.fingerprint("s1").digest;
    let marked = a.marked_fingerprint("s1");

    let context_db = a.module.inner.db.as_ref().unwrap();
    crate::legacy_projects::joins::apply_project_join_for_test(context_db, old_proj, new_proj);

    assert_ne!(a.fingerprint("s1").digest, before);
    assert_eq!(a.marked_fingerprint("s1"), marked);
    for table in [
        "primer_candidates",
        "memory_decision_receipts",
        "notes",
        "memory_activity_ledger",
    ] {
        assert_eq!(
            count(
                &a.conn(),
                &format!("SELECT count(*) FROM {table} WHERE project_path = '{old_proj}'")
            ),
            0,
            "{table}"
        );
        assert!(
            count(
                &a.conn(),
                &format!("SELECT count(*) FROM {table} WHERE project_path = '{new_proj}'")
            ) > 0,
            "{table}"
        );
    }
    assert_eq!(
        crate::legacy_projects::joins::project_aliases(&a.conn())
            .unwrap()
            .get(old_proj)
            .map(String::as_str),
        Some(new_proj)
    );
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    for table in [
        "session_projects",
        "notes",
        "memory_publications",
        "memory_pending_facts",
        "memory_stage_attempts",
    ] {
        assert_eq!(
            count(
                &a.conn(),
                &format!("SELECT count(*) FROM {table} WHERE project_path = '{old_proj}'")
            ),
            0,
            "{table}"
        );
        assert!(
            count(
                &a.conn(),
                &format!("SELECT count(*) FROM {table} WHERE project_path = '{new_proj}'")
            ) > 0,
            "{table}"
        );
    }
}

#[tokio::test]
async fn fleet_join_and_archive_freeze_preserve_the_exported_baseline_in_both_orders() {
    let old = "pj-0000000000000001";
    let new = "pj-0000000000000002";
    for point in ["prepare ready to freeze", "prepare frozen"] {
        let (a, _) = machines(&["s1"]);
        seed(&a.conn(), "s1", old);
        a.conn()
            .execute("UPDATE memory_pending_facts SET project_path = ?1", [old])
            .unwrap();
        let plan = Plan::at(point, 0, Mode::Pause);
        tokio::join!(
            crash::PLAN.scope(Arc::clone(&plan), a.archive(ARCHIVED, &["s1"])),
            async {
                plan.reached().await;
                crate::legacy_projects::joins::apply_project_join_for_test(
                    a.module.inner.db.as_ref().unwrap(),
                    old,
                    new,
                );
                plan.go_on();
            }
        );
        let journal = a.module.journal().contents().unwrap();
        assert_eq!(
            journal
                .session(RUNNER, HARNESS, "s1")
                .unwrap()
                .baseline
                .as_deref(),
            Some(a.marked_fingerprint("s1").as_str())
        );
        assert_eq!(
            a.conn()
                .query_row(
                    "SELECT project_path FROM session_projects WHERE session_id='s1'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            new
        );
    }
}

#[tokio::test]
async fn moving_back_maps_closed_project_rows_before_the_chat_is_served() {
    let old = "pj-0000000000000001";
    let new = "pj-0000000000000002";
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", old);
    a.conn()
        .execute("UPDATE memory_pending_facts SET project_path = ?1", [old])
        .unwrap();
    move_session(&a, &b, CUT, "machine-b").await;
    let hidden = a.marked_fingerprint("s1");
    crate::legacy_projects::joins::apply_project_join_for_test(
        a.module.inner.db.as_ref().unwrap(),
        old,
        new,
    );
    assert_eq!(a.marked_fingerprint("s1"), hidden);
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM session_projects WHERE project_path='pj-0000000000000002'"
        ),
        1
    );
    move_session(&b, &a, BACK, "machine-a").await;
    assert_eq!(a.gate("s1"), Ok(()));
    let journal = a.module.journal().contents().unwrap();
    assert_eq!(
        journal
            .session(RUNNER, HARNESS, "s1")
            .unwrap()
            .baseline
            .as_deref(),
        Some(a.marked_fingerprint("s1").as_str())
    );
    assert_eq!(
        a.conn()
            .query_row(
                "SELECT project_path FROM session_projects WHERE session_id='s1'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        new
    );
}

#[tokio::test]
async fn legacy_mover_rekeys_both_open_and_closed_chats_and_settles() {
    let (a, _) = machines(&["s1", "s2"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&a.conn(), "s2", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    let before = a.marked_fingerprint("s1");
    let db = a.module.inner.db.as_ref().unwrap();
    crate::legacy_projects::move_legacy_project_for_test(db, PROJECT, "pj-0000000000000002");
    assert_eq!(a.marked_fingerprint("s1"), before);
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM session_projects WHERE project_path='pj-0000000000000002'"
        ),
        2
    );
    assert!(crate::legacy_projects::legacy_project_keys(db)
        .unwrap()
        .is_empty());
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
}

#[tokio::test]
async fn r2_unreadable_journal_join_marker_and_recovery() {
    let old = "pj-0000000000000001";
    let new = "pj-0000000000000002";
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", old);
    let journal = journal_file::path(&a.db);
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(&journal, "not a journal").unwrap();
    let db = a.module.inner.db.as_ref().unwrap();
    crate::legacy_projects::joins::apply_project_join_for_test(db, old, new);
    assert_eq!(count(&a.conn(), "SELECT count(*) FROM session_projects WHERE session_id='s1' AND project_path='pj-0000000000000002'"), 1);
    assert_eq!(
        crate::legacy_projects::joins::project_aliases(&a.conn())
            .unwrap()
            .get(old)
            .map(String::as_str),
        Some(new)
    );
    assert_eq!(std::fs::read(&journal).unwrap(), b"not a journal");
    assert!(crate::legacy_projects::legacy_project_keys(db).is_ok());
    assert_eq!(a.gate("s1"), Ok(()));
    let startup = Journal::load(journal);
    assert_eq!(
        startup.gate().check(&key("s1")).unwrap_err().code,
        SESSION_MOVING
    );
}

/// Crash at every write point of a restore `activate` on the Mac that archived
/// the chat (both `reboot(true)` and `reboot(false)` after step 4, plus `abort` before
/// and after step 4).
#[tokio::test]
async fn audit_q2_crash_at_every_write_of_restore_activate_and_abort_rules() {
    let setup = || async {
        let (a, _) = machines(&["s1"]);
        seed(&a.conn(), "s1", PROJECT);
        let archived_fp = a.fingerprint("s1");
        a.archive(ARCHIVED, &["s1"]).await;
        restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
        a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        (a, archived_fp)
    };

    let (a, expected_fp) = setup().await;
    let image = a.into_image().await;
    let probe_machine = image.machine();
    let plan = Plan::record();
    let params = restore_params(RESTORE, Some(ARCHIVED), &["s1"]);
    let expected_reply = stopped_at(
        &plan,
        probe_machine.call("agent_data.activate", params.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    let points = plan.passed();
    assert!(!points.is_empty());
    eprintln!("Same-lineage restore write points: {}", points.len());
    drop(probe_machine);

    for (index, point) in points.iter().enumerate() {
        let occurrence = points[..index].iter().filter(|seen| *seen == point).count();
        let a = image.machine();
        let crash_plan = Plan::at(point, occurrence, Mode::Crash);
        assert!(
            stopped_at(&crash_plan, a.call("agent_data.activate", params.clone()))
                .await
                .is_none(),
            "{point}#{occurrence} was not reached"
        );

        // Before step 4 (the undo image, and the claim of the chat in the
        // store): still `Staged`, never readable, and `abort` succeeds cleanly.
        let before_step_4 = point == "activate undo image written" || point == "activate claimed";
        if before_step_4 {
            assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
            assert_eq!(a.gate("s1"), Err(SESSION_MOVING));
            let a = reboot_machine(a, true).await;
            assert_eq!(a.moving("s1"), Some((RESTORE.into(), MovingState::Staged)));
            assert_journal_0_4_0_compatible(&a, &format!("crashed at {point}"));
            assert_eq!(
                a.restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
                    .await
                    .unwrap(),
                json!({})
            );
            assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
            assert_eq!(a.fingerprint("s1"), expected_fp);
            assert_eq!(
                facts(&a.conn(), "pub-s1"),
                [reserved(0, ARCHIVED), applied(1)]
            );
        } else {
            // At or after step 4: `abort` is refused before reboot; chat is never readable
            // half-installed (`SESSION_MOVING` unless step 7 already recorded `Activated`).
            if point != "agent_data.activate recorded" {
                assert_eq!(a.gate("s1"), Err(SESSION_MOVING), "{point}");
            }
            let abort_err = a
                .restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
                .await
                .unwrap_err();
            assert_eq!(code(&abort_err), "invalid_state", "{point}");

            let a = reboot_machine(a, true).await;
            assert_journal_0_4_0_compatible(&a, &format!("recovered after {point}"));
            assert_eq!(a.status(RESTORE).await, "activated", "{point}");
            assert_eq!(a.gate("s1"), Ok(()), "{point}");
            a.setup("s1").unwrap();
            assert_eq!(a.fingerprint("s1"), expected_fp, "{point}");
            assert_eq!(
                facts(&a.conn(), "pub-s1"),
                [waiting(0), applied(1)],
                "{point}"
            );
            assert!(!source::cut_folder(&a.db, RESTORE).exists(), "{point}");
            // Driver's repeat with `sourceCutId` replays; wrong `sourceCutId` is `id_reused`.
            assert_eq!(
                a.call("agent_data.activate", params.clone()).await.unwrap(),
                expected_reply,
                "{point}"
            );
            let reused = a
                .restore("activate", RESTORE, Some(UNRELATED_SOURCE), &["s1"])
                .await
                .unwrap_err();
            assert_eq!(code(&reused), "id_reused", "{point}");
        }
    }
}

/// A restore's first activate and abort must name its import; after
/// activation starts, only that exact request can continue it. An old
/// reader cannot accept restore requests even though it reads the journal.
#[tokio::test]
async fn audit_q3_repeat_rules_cross_step_mismatch_dead_activate_request_and_rollback_decode() {
    // 1. `with_restore_source` cannot skip `import` or replay across cuts:
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    // Unseen cut: abort without sourceCutId, then repeat abort WITH sourceCutId -> `id_reused`
    // because `restore_source` has no `import` receipt!
    a.restore("abort", RESTORE, None, &["s1"]).await.unwrap();
    let err = a
        .restore("abort", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "id_reused");
    // And `import` on that aborted cut is refused `invalid_state`, never skipped:
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    let err = a
        .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "invalid_state");

    // Neither a wrong nor a missing member can claim the next step.
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    for op in ["activate", "abort"] {
        for source in [Some(UNRELATED_SOURCE), None] {
            let err = a
                .restore(op, RESTORE_AGAIN, source, &["s1"])
                .await
                .unwrap_err();
            assert_eq!(code(&err), "invalid_state", "{op} {source:?}");
        }
    }
    assert_eq!(a.status(RESTORE_AGAIN).await, "imported");
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();

    // A plain move's receiver and source do not accept a source cut.
    let (m1, m2) = machines(&["s1"]);
    seed(&m1.conn(), "s1", PROJECT);
    m1.send_out(CUT, &["s1"]).await;
    m2.op("import", CUT, &["s1"]).await.unwrap();
    assert_eq!(
        code(
            &m2.restore("activate", CUT, Some(UNRELATED_SOURCE), &["s1"])
                .await
                .unwrap_err()
        ),
        "invalid_state"
    );
    assert_eq!(
        code(
            &m1.restore("abort", CUT, Some(UNRELATED_SOURCE), &["s1"])
                .await
                .unwrap_err()
        ),
        "invalid_state"
    );

    // An interrupted install still holds the exact original request.
    let (h, _) = machines(&["s1"]);
    seed(&h.conn(), "s1", PROJECT);
    h.archive(ARCHIVED, &["s1"]).await;
    restore_file(&h.shared, ARCHIVED, RESTORE_THIRD, "s1");
    h.restore("import", RESTORE_THIRD, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let lock = hold_store(&h);
    let err = h
        .restore("activate", RESTORE_THIRD, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "unavailable");
    assert!(h.module.journal().contents().unwrap().cuts[RESTORE_THIRD]
        .activate_request
        .is_some());
    drop(lock);
    for source in [Some(UNRELATED_SOURCE), None] {
        let err = h
            .restore("activate", RESTORE_THIRD, source, &["s1"])
            .await
            .unwrap_err();
        assert_eq!(code(&err), "id_reused");
    }
    h.restore("activate", RESTORE_THIRD, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();

    // 4. Rollback to 0.4.0 wire decoder rejects `sourceCutId` with `invalid_request` (Abort),
    //    never reaching `recorded_request` (`unavailable` / Retry):
    for op in [
        cortexkit_role_agent_data::Op::Import,
        cortexkit_role_agent_data::Op::Activate,
        cortexkit_role_agent_data::Op::Abort,
    ] {
        let wire_params = restore_params(RESTORE, Some(ARCHIVED), &["s1"]);
        let err = contract_0_4_0::decode_cut_op(op.method(), &wire_params).unwrap_err();
        assert_eq!(code(&err), "invalid_request");
        assert_eq!(
            cortexkit_role_agent_data::errors::driver_action_for(op, &err.code),
            DriverAction::Abort
        );
    }
}

/// A 0.4.0 reader can decode the journal after refused imports and activates,
/// different-lineage restores, retries after abort, and multi-session restores.
#[tokio::test]
async fn audit_q4_journal_0_4_0_reads_all_uncovered_restore_states() {
    let (a, c) = machines(&["s1", "s2"]);
    seed(&a.conn(), "s1", PROJECT);
    seed(&a.conn(), "s2", PROJECT);
    a.archive(ARCHIVED, &["s1", "s2"]).await;
    assert_journal_0_4_0_compatible(&a, "two-session archived");

    // 1. Multi-ref restore import refused halfway (s1 staged, s2 local_advanced on `c`):
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    restore_file(&a.shared, ARCHIVED, RESTORE, "s2");
    seed(&c.conn(), "s2", PROJECT);
    let err = c
        .restore("import", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "local_advanced");
    assert!(
        !journal_file::path(&c.db).exists(),
        "refused first import writes no journal"
    );
    assert!(!source::cut_folder(&c.db, RESTORE).exists());
    c.conn()
        .execute("DELETE FROM compartments WHERE session_id = 's2'", [])
        .unwrap();
    c.conn()
        .execute("DELETE FROM notes WHERE session_id = 's2'", [])
        .unwrap();
    c.conn()
        .execute("DELETE FROM session_projects WHERE session_id = 's2'", [])
        .unwrap();
    c.conn()
        .execute(
            "DELETE FROM memory_pending_facts WHERE publication_id = 'pub-s2'",
            [],
        )
        .unwrap();
    c.conn()
        .execute(
            "DELETE FROM memory_stage_attempts WHERE publication_id = 'pub-s2'",
            [],
        )
        .unwrap();
    c.conn()
        .execute(
            "DELETE FROM memory_publications WHERE publication_id = 'pub-s2'",
            [],
        )
        .unwrap();

    // 2. Aborted restore on fresh Mac `c` (where SessionEntry is pruned by `retain_mut`),
    //    followed by another restore that stages, refuses pre-step-4 activate (`digest_mismatch`),
    //    repairs, and activates:
    c.restore("import", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    assert_journal_0_4_0_compatible(&c, "fresh mac staged");
    c.restore("abort", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    assert_journal_0_4_0_compatible(&c, "fresh mac aborted");
    assert!(
        c.entry("s1").is_none(),
        "fresh mac abort prunes empty SessionEntry"
    );

    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s2");
    c.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    let staged_path = receiver::staged_file(&c.db, RESTORE_AGAIN, &source::session_ref(&key("s2")));
    let good_bytes = std::fs::read(&staged_path).unwrap();
    std::fs::write(&staged_path, b"corrupted").unwrap();
    let err = c
        .restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "digest_mismatch");
    assert_journal_0_4_0_compatible(&c, "after pre-step-4 activate digest_mismatch");
    std::fs::write(&staged_path, &good_bytes).unwrap();
    c.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    assert_journal_0_4_0_compatible(&c, "fresh mac second restore activated");

    // 3. Mismatch-log path on `a` (two archive cuts + two restore cuts in one journal):
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    a.archive(ARCHIVED_SECOND, &["s1", "s2"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE_THIRD, "s1");
    restore_file(&a.shared, ARCHIVED, RESTORE_THIRD, "s2");
    a.restore("import", RESTORE_THIRD, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    assert_journal_0_4_0_compatible(&a, "mismatch-log staged");
    a.restore("activate", RESTORE_THIRD, Some(ARCHIVED), &["s1", "s2"])
        .await
        .unwrap();
    assert_journal_0_4_0_compatible(&a, "mismatch-log activated");
}

#[tokio::test]
async fn the_previous_journal_reader_decodes_a_marked_baseline_but_compares_it_as_raw() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    assert_journal_0_4_0_compatible(&a, "marked baseline");
    let old: journal_0_4_0::Contents = serde_json::from_slice(&a.journal_bytes()).unwrap();
    let saved = old.sessions[0].baseline.as_deref();
    assert_eq!(saved, Some(a.marked_fingerprint("s1").as_str()));
    // The older module always compared a raw body digest. The journal
    // was readable but the old comparison cannot match the marker.
    let local = snapshot::Local {
        fingerprint: a.fingerprint("s1"),
        colliding: 0,
    };
    assert_eq!(
        receiver::verdict(&local, saved),
        cortexkit_role_agent_data::diverged::DivergedState::Advanced
    );
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    a.conn().execute_batch("PRAGMA foreign_keys=OFF;
      DELETE FROM memory_pending_facts; DELETE FROM memory_stage_attempts; DELETE FROM memory_publications;
      DELETE FROM notes; DELETE FROM compartments; DELETE FROM session_projects;").unwrap();
    let local = snapshot::Local {
        fingerprint: a.fingerprint("s1"),
        colliding: 0,
    };
    assert_eq!(local.fingerprint.rows, 0);
    assert_eq!(
        receiver::verdict(&local, saved),
        cortexkit_role_agent_data::diverged::DivergedState::AtCut
    );
    let (reply, logs) = crate::test_log::logged_async(a.diverged(RESTORE, &["s1"])).await;
    assert_eq!(reply.unwrap(), ["at_cut"]);
    assert_eq!(
        logs.matches("a recorded move baseline but no local rows to lose")
            .count(),
        1,
        "{logs}"
    );
    assert!(
        logs.contains("INFO") && logs.contains("s1") && logs.contains(RESTORE),
        "{logs}"
    );
}

/// A runner alone is not enough: describe needs a live store this build can use.
#[tokio::test]
async fn audit_q5_describe_no_runner_bytes_and_live_db_version_mismatch() {
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");

    let no_runner_bytes = b
        .module
        .agent_data(
            ENTORHINAL,
            br#"{"method":"agent_data.describe","params":{}}"#,
        )
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(no_runner_bytes).unwrap(),
        r#"{"archive":true,"external":false,"ref_kinds":[],"stores":[{"name":"session-history","sync_class":"agent"},{"name":"session-state","sync_class":"machine_local"},{"name":"project-memory","sync_class":"shared_merged"},{"name":"indexes","sync_class":"machine_local"}]}"#,
        "describe with no ready runner must be byte-identical to 0.4.0"
    );
    *b.shared.ready_participants.lock().unwrap() = vec!["thalamus-harness".into()];
    let good = b.call("agent_data.describe", json!({})).await.unwrap();
    let current = formats::format(i64::from(SCHEMA_VERSION));
    // Older archives still install: only the list of numbers was added.
    assert_eq!(
        good["formats"]["reads"],
        json!([
            formats::format(113),
            formats::format(114),
            formats::format(115),
            formats::format(116),
            formats::format(117),
            formats::format(118),
            formats::format(119),
            formats::format(120),
            formats::format(121),
            formats::format(122),
            formats::format(123),
            formats::format(124),
            current
        ])
    );

    // Simulate finding an incompatible newer store while the module is running.
    b.conn()
        .execute_batch(
            "BEGIN;
             INSERT INTO schema_migrations(version, description, applied_at) VALUES (999, 'future', 0);
             UPDATE cortexkit_schema_needed SET version = 999 WHERE namespace = 'context';
             COMMIT;",
        )
        .unwrap();
    let bad = b.call("agent_data.describe", json!({})).await.unwrap();
    assert_eq!(bad["ref_kinds"], json!([]));
    assert!(bad.get("formats").is_none());
    for op in ["diverged", "import"] {
        let err = b.op(op, RESTORE, &["s1"]).await.unwrap_err();
        assert_eq!(code(&err), "incompatible_version", "{op}");
        assert_eq!(
            err.detail,
            Some(json!({"found": current, "required": formats::format(999)}))
        );
    }
}

/// A plain move out (`a` to `b`) and back (`b` to `a`) produces 0.4.0-identical
/// wire replies and journal bytes on both machines, with no `sourceCutId` or `formats`.
#[tokio::test]
async fn audit_q6_plain_move_out_and_back_wire_and_journal_unchanged() {
    let box_b = "00112233445566778899aabbccddeeff";
    let box_a = "ffeeddccbbaa99887766554433221100";
    let (a, b) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let initial_fp = a.fingerprint("s1");

    // Move out: a -> b
    assert_eq!(
        a.call("agent_data.busy", json!({"refs": refs(&["s1"])}))
            .await
            .unwrap(),
        json!({"refs": [{"state": "idle"}]})
    );
    let prep_out = a.send_out(CUT, &["s1"]).await;
    assert_eq!(
        prep_out["items"][0]["format"],
        formats::format(i64::from(SCHEMA_VERSION))
    );
    assert_eq!(b.diverged(CUT, &["s1"]).await.unwrap(), ["at_cut"]);
    let imp_out = b.op("import", CUT, &["s1"]).await.unwrap();
    assert_eq!(imp_out["items"][0].get("dropped"), None);
    a.release_to_box(CUT, &["s1"], "holder-b", box_b).await;
    assert_eq!(b.op("activate", CUT, &["s1"]).await.unwrap(), json!({}));

    assert_journal_0_4_0_compatible(&a, "plain move out source");
    assert_journal_0_4_0_compatible(&b, "plain move out receiver");

    // Move back: b -> a
    let _prep_back = b.send_out(BACK, &["s1"]).await;
    assert_eq!(a.diverged(BACK, &["s1"]).await.unwrap(), ["at_cut"]);
    a.op("import", BACK, &["s1"]).await.unwrap();
    b.release_to_box(BACK, &["s1"], "holder-a", box_a).await;
    assert_eq!(a.op("activate", BACK, &["s1"]).await.unwrap(), json!({}));

    assert_journal_0_4_0_compatible(&a, "plain move back receiver");
    assert_journal_0_4_0_compatible(&b, "plain move back source");
    assert_eq!(a.fingerprint("s1"), initial_fp);
    assert_eq!(a.gate("s1"), Ok(()));
    assert_eq!(b.gate("s1"), Err(SESSION_MOVED));

    for (label, machine) in [("a", &a), ("b", &b)] {
        let raw =
            String::from_utf8(std::fs::read(journal_file::path(&machine.db)).unwrap()).unwrap();
        assert!(
            !raw.contains("sourceCutId"),
            "{label} journal contains sourceCutId"
        );
        assert!(!raw.contains("formats"), "{label} journal contains formats");
    }
}

/// `Service::recover` finishes an interrupted restore `activate` and records
/// `sourceCutId` even when `agent_data` moves are disabled (`Service::new(false)`).
#[tokio::test]
async fn audit_q2_recover_restore_with_moves_disabled() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    let expected_fp = a.fingerprint("s1");
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let lock = hold_store(&a);
    let err = a
        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "unavailable");
    drop(lock);

    let a = reboot_machine(a, false).await;
    assert_journal_0_4_0_compatible(&a, "recovered with moves disabled");
    assert_eq!(a.gate("s1"), Ok(()));
    assert_eq!(a.fingerprint("s1"), expected_fp);
    assert_eq!(facts(&a.conn(), "pub-s1"), [waiting(0), applied(1)]);
    let recorded: Value = serde_json::from_str(
        &a.module.journal().contents().unwrap().cuts[RESTORE].receipts["agent_data.activate"]
            .request,
    )
    .unwrap();
    assert_eq!(recorded["sourceCutId"], ARCHIVED);
}
