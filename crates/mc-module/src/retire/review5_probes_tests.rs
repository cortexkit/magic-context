//! Fifth independent review probes for `retire` (`5d85a2285a`).
//!
//! Defect probes (`review5_defect_*`) assert the safety and completeness rules
//! stated in `designs/retire-entorhinal-owns-1201.md` and the review brief:
//! each fails on `5d85a2285a` to demonstrate the fault and passes once fixed.
//! Verification controls (`review5_control_*`) verify the sound paths, byte
//! scans, statement/call counts, migration 114 shapes, and earlier claims.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cortexkit_bus_trait::{RegisterEntry, Revision as BusRevision, WatchEvent};
use cortexkit_role_agent_data::step::Step;
use cortexkit_role_compaction::read::{Cursor, Head, ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use rusqlite::{params, Connection};
use serde_json::json;

use super::fixture_tests::{
    add_legacy_tables, dump_without_retire, everything, seed_messages, seed_session, store, AGENT,
    GONE, HARNESS, OTHER, PROJECT,
};
use super::support_tests::{
    complete, held_by, keep_state, nothing_listed, opened, unopened, Listed, TestHost,
};
use crate::agent_data::journal::{Cut, Import, Imports, Journal, Prepared, Released};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::{live_schema_version, ContextDb};
use crate::module::Module;
use crate::pass::Settings;
use crate::retire::listing::{read_pages, Listing, Page, RetiredChats, MAX_PAGES};
use crate::retire::rows::{self, Role, Row};
use crate::retire::wire::decode_page;
use crate::retire::{round, Retire, REPEAT_AFTER};
use crate::route::{Project, Route};
use crate::routing::{self, Router};
use crate::store::Store;

const RUNNER: &str = "thalamus";
const RETIRED: &str = "agent-retired";
const LIVE_AGENT: &str = "agent-live";

fn count_summaries(conn: &Connection, session: &str, harness: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM compartments WHERE session_id = ?1 AND harness = ?2",
        params![session, harness],
        |row| row.get(0),
    )
    .unwrap()
}

fn stamp(conn: &Connection, runner: &str, harness: &str, session: &str, agent: &str) {
    rows::insert(
        conn,
        &Row {
            session: SessionRef::new(runner, harness, session),
            agent_id: agent.into(),
            role: Role::Head,
        },
        1,
    )
    .unwrap();
}

// ============================================================================
// DEFECT PROBES (asserting design rules; expected to FAIL on 5d85a2285a)
// ============================================================================

/// Finding 1A (Q1 & Q4): When a retired agent's chat was moved here and never
/// opened here (`opened_here: false`), Entorhinal holds `harness: null,
/// session: null` for that binding and always returns `also_held_by: []`
/// (`testdata/agent-retired-chats-v1/README.md:45-46`). After `round::group`
/// resolves `(ref_kind, ref)` -> `shared_ses` via `journal.activated_imports()`,
/// Magic Context never checks whether another harness holds `shared_ses`,
/// deleting a live Alfonso's unstamped chat under another harness whole and
/// closing `shared_ses` forever.
#[tokio::test(start_paused = true)]
async fn review5_defect_1a_unopened_moved_retired_chat_preserves_live_agents_shared_chat_id_under_another_harness(
) {
    const SHARED: &str = "ses_shared_cross_harness";
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    add_legacy_tables(&conn);

    // Retired Alfonso's moved-in chat under ("broca", SHARED) and Live Alfonso's
    // pre-114 / move-in / plugin chat under ("pi", SHARED) (no session_agent row).
    assert!(seed_session(&conn, SHARED, "broca", 1).is_empty());
    assert!(seed_session(&conn, SHARED, "pi", 2).is_empty());
    conn.execute(
        "INSERT INTO recalls (tag_id, session_id, original_content, created_at)
         VALUES (1, ?1, 'live alfonso recall text', 1)",
        [SHARED],
    )
    .unwrap();

    // The fixture's seed writes as many summaries as the table's keys allow
    // under the second harness; what counts is that none of them goes.
    let live_before = count_summaries(&conn, SHARED, "pi");
    assert!(live_before > 0);
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new("broca", "broca", SHARED));
    keep_state(&host.store, &SessionRef::new(RUNNER, "pi", SHARED));
    *host.imports.lock().unwrap() = Imports::Read(vec![Import {
        ref_kind: "broca-session".into(),
        reference: "ref-retired-unopened".into(),
        runner: "broca".into(),
        harness: "broca".into(),
        session: SHARED.into(),
    }]);

    // Exact Entorhinal wire shape for `opened_here: false`: `also_held_by` is [].
    let listed = Listed::with([complete(
        vec![unopened(RETIRED, "broca-session", "ref-retired-unopened")],
        true,
    )]);
    let retire = Retire::new(listed, Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;

    let conn = host.conn.lock().unwrap();
    let live_summaries = count_summaries(&conn, SHARED, "pi");
    let live_state = host
        .store
        .memory_context(&SessionRef::new(RUNNER, "pi", SHARED));
    assert_eq!(
        live_summaries, live_before,
        "live Alfonso's ('pi', {SHARED}) summaries were deleted via an unopened moved retired chat"
    );
    // Left stored whole, for a holder the list does not cover.
    assert_eq!(
        rows::decided(&conn, SHARED)
            .unwrap()
            .map(|(state, _)| state),
        Some("left_stored".to_owned())
    );
    assert_eq!(count_summaries(&conn, SHARED, "broca"), 1);
    assert!(
        live_state.is_some(),
        "live Alfonso's ('pi', {SHARED}) sessions.db state was wiped"
    );
    assert!(
        host.gate
            .check(&SessionRef::new(RUNNER, "pi", SHARED))
            .is_ok(),
        "live Alfonso's ('pi', {SHARED}) was permanently closed in Gate"
    );
}

/// Finding 1B (Q1 & Q4): Reverse direction — Retired Alfonso's chat WAS opened
/// here (`opened_here: true` under `"broca"`), while Live Alfonso's chat with
/// the same `session` id under `"pi"` was moved to this computer and activated
/// (`Step::Activated` in the move journal, rows installed in `context.db`, no
/// `session_agent` row yet, and `opened_here: false` in Entorhinal so
/// Entorhinal has `session: null` for Live Alfonso and omits it from
/// `also_held_by`). Deleting by `session` id destroys Live Alfonso's activated
/// moved chat before Live Alfonso ever opens it here.
#[tokio::test(start_paused = true)]
async fn review5_defect_1b_opened_retired_chat_preserves_live_agents_unopened_activated_moved_chat_sharing_id(
) {
    const SHARED: &str = "ses_shared_with_live_import";
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());

    assert!(seed_session(&conn, SHARED, "broca", 1).is_empty());
    assert!(seed_session(&conn, SHARED, "pi", 2).is_empty());
    stamp(&conn, "broca", "broca", SHARED, RETIRED);
    let live_before = count_summaries(&conn, SHARED, "pi");
    assert!(live_before > 0);

    let journal = Journal::in_memory();
    journal
        .change(|contents| {
            contents.cuts.insert(
                "cut-live-import".into(),
                Cut {
                    step: Step::Activated,
                    imported: vec![Prepared {
                        ref_kind: "pi-session".into(),
                        reference: "ref-live-unopened".into(),
                        runner: RUNNER.into(),
                        harness: "pi".into(),
                        session: SHARED.into(),
                        session_ref: format!("sref-{SHARED}"),
                        start: 0,
                        end: 10,
                        digest: "d".repeat(64),
                        body: "b".repeat(64),
                    }],
                    ..Cut::default()
                },
            );
        })
        .unwrap();

    let host = Arc::new(TestHost::new(conn, dir.path()));
    *host.imports.lock().unwrap() = journal.activated_imports();

    // Entorhinal only lists retired agents' bindings, and has `session: null`
    // for Live Alfonso's unopened binding, so `also_held_by` is empty.
    let listed = Listed::with([complete(
        vec![opened(RETIRED, RETIRED, "broca", SHARED)],
        true,
    )]);
    let retire = Retire::new(listed, Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;

    let conn = host.conn.lock().unwrap();
    assert_eq!(
        count_summaries(&conn, SHARED, "pi"),
        live_before,
        "live Alfonso's activated moved chat ('pi', {SHARED}) was deleted before first open"
    );
}

/// Finding 1C (Q1 & Q4): Within one `Retire::decide` round over multiple
/// chats, later chats in `grouped.chats` are not held in `Gate` while earlier
/// chats are being deleted. A live Alfonso's chat sharing `"ses_z_late"` that
/// is imported & activated via `agent-data` (which checks `Gate`, sees no
/// hold, and writes no `session_agent` row) while `"ses_a_first"` is deleting
/// is immediately wiped when the loop advances to `"ses_z_late"`.
#[tokio::test(start_paused = true)]
async fn review5_defect_1c_late_chat_in_round_preserves_live_import_activated_during_earlier_delete(
) {
    const FIRST: &str = "ses_a_first";
    const LATE: &str = "ses_z_late";

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, FIRST, "broca", 1).is_empty());
    assert!(seed_session(&conn, LATE, "broca", 1).is_empty());

    let host = Arc::new(TestHost::new(conn, dir.path()));
    let gate_check_host = Arc::clone(&host);
    let late_held = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&late_held);
    *host.on_stop.lock().unwrap() = Some(Box::new(move |conn| {
        // Whether LATE is held when FIRST is stopped. Under the rule that a
        // round holds every chat before it deletes any, it is, so a real
        // activate is refused. The raw write below stands for a holder that
        // arrives anyway before the round looks for holders: the look finds
        // it, and LATE is left stored whole.
        seen.lock()
            .unwrap()
            .push(gate_check_host.gate.retired(LATE).is_some());
        if count_summaries(conn, LATE, "pi") == 0 {
            conn.execute(
                "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                     title, content, created_at)
                 VALUES (?1, 'pi', 99, 1, 5, 'Live moved summary', 'Live moved body', 10)",
                [LATE],
            )
            .unwrap();
            *gate_check_host.imports.lock().unwrap() = Imports::Read(vec![Import {
                ref_kind: "pi-session".into(),
                reference: "ref-live-arrived-mid-round".into(),
                runner: RUNNER.into(),
                harness: "pi".into(),
                session: LATE.into(),
            }]);
        }
    }));

    let listed = Listed::with([complete(
        vec![
            opened(RETIRED, RETIRED, "broca", FIRST),
            opened(RETIRED, RETIRED, "broca", LATE),
        ],
        true,
    )]);
    let retire = Retire::new(listed, Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;

    let conn = host.conn.lock().unwrap();
    // The round's chats are stopped in turn before any is deleted, LATE
    // last: at every stop LATE was already held.
    // (A later stop, of FIRST's delete, comes after LATE was decided.)
    let held = late_held.lock().unwrap().clone();
    assert!(
        held.len() >= 2 && held[..2].iter().all(|held| *held),
        "{held:?}"
    );
    assert_eq!(
        count_summaries(&conn, LATE, "pi"),
        1,
        "live Alfonso's ('pi', {LATE}) activated while {FIRST} was deleting was wiped in the same round"
    );
    assert_eq!(
        rows::decided(&conn, LATE).unwrap().map(|(state, _)| state),
        Some("left_stored".to_owned())
    );
    assert_eq!(
        rows::decided(&conn, FIRST).unwrap().map(|(state, _)| state),
        Some("deleted".to_owned())
    );
}

/// Finding 2 (Q1 Timing): Condition 1 requires two complete reads of
/// Entorhinal's list at least 60 s apart. Because `Retire::decide` stamps `at`
/// *after* `self.source.read().await` finishes (`round.rs:148`), a second read
/// that starts 1 s after the first (fetching `GONE` on page 1 at `t = 1 s`) and
/// spends 60 s reading 15 slow trailing pages (`4 s < wire::BUDGET = 5 s` per
/// page) finishes at `t = 61 s` and immediately deletes `GONE` — even though
/// Entorhinal was asked about `GONE` only 1 second apart.
#[tokio::test(start_paused = true)]
async fn review5_defect_2_second_read_started_one_second_after_first_does_not_delete_when_later_pages_take_a_minute(
) {
    struct SlowTrailingPages {
        round: AtomicUsize,
    }

    impl RetiredChats for Arc<SlowTrailingPages> {
        async fn read(&self) -> Listing {
            let n = self.round.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return complete(vec![opened(RETIRED, RETIRED, HARNESS, GONE)], true);
            }
            // Round 2 starts at t = 1 s: page 1 (holding GONE) returns at t = 1 s;
            // pages 2..=16 each take 4 s (within the 5 s per-page budget).
            read_pages(|cursor| async move {
                match cursor.as_deref() {
                    None => Ok(Page {
                        chats: vec![opened(RETIRED, RETIRED, HARNESS, GONE)],
                        next_cursor: Some("c1".into()),
                        caught_up: true,
                    }),
                    Some(c) => {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        let idx: usize = c.strip_prefix('c').unwrap().parse().unwrap();
                        let next = (idx < 15).then(|| format!("c{}", idx + 1));
                        Ok(Page {
                            chats: vec![opened(
                                RETIRED,
                                RETIRED,
                                HARNESS,
                                &format!("ses_other_page_{idx}"),
                            )],
                            next_cursor: next,
                            caught_up: true,
                        })
                    }
                }
            })
            .await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    let source = Arc::new(SlowTrailingPages {
        round: AtomicUsize::new(0),
    });
    let retire = Retire::new(source, Arc::clone(&host));

    // Read 1 at t = 0.
    retire.check().await;
    assert_eq!(
        count_summaries(&host.conn.lock().unwrap(), GONE, HARNESS),
        2
    );

    // Read 2 starts only 1 second later (t = 1 s)!
    tokio::time::advance(Duration::from_secs(1)).await;
    retire.check().await;

    let conn = host.conn.lock().unwrap();
    assert_eq!(
        count_summaries(&conn, GONE, HARNESS),
        2,
        "GONE was deleted even though Read 2 started 1 s after Read 1 and read GONE on page 1 at t = 1 s"
    );
}

/// Finding 3 (Q1 Process): When `context.db` is reached through a symbolic link
/// before the target database file exists (fresh install / symlinked mount),
/// `serving_lock::path` fails `canonicalize()` on the dangling link and falls
/// back to `link_dir/context.db.serving.lock` instead of resolving the symlink
/// target (`real_dir/context.db.serving.lock`). Once `real_dir/context.db` is
/// created, a second process locks `real_dir/context.db.serving.lock` while
/// Process 1's `ContextDb::create(&link_db)` sees `link_db.exists() == true`
/// and opens the same `real_dir/context.db` — two serving processes at once.
#[cfg(unix)]
#[tokio::test]
async fn review5_defect_3_serving_lock_blocks_second_process_when_first_started_on_dangling_symlink(
) {
    use crate::serving_lock::tests::{hold_in_child, start_holder};

    if hold_in_child().await {
        return;
    }
    let real_dir = tempfile::tempdir().unwrap();
    let link_dir = tempfile::tempdir().unwrap();
    let real_db = real_dir.path().join("context.db");
    let link_db = link_dir.path().join("context.db");
    std::os::unix::fs::symlink(&real_db, &link_db).unwrap();
    assert!(!real_db.exists(), "target db does not exist yet");

    let first_lock_path = crate::serving_lock::path(&link_db).unwrap();

    // The child acquires via `link_db` while it is still dangling.
    let (_, test) = concat!(
        module_path!(),
        "::review5_defect_3_serving_lock_blocks_second_process_when_first_started_on_dangling_symlink"
    )
    .split_once("::")
    .unwrap();
    let (child, _connection) = start_holder(&link_db, Some(test)).await;
    tokio::time::pause();
    let second_lock = tokio::time::timeout(
        Duration::from_secs(5),
        crate::serving_lock::acquire(&real_db, Duration::from_millis(400)),
    )
    .await
    .expect("the contender must finish even while the child holds the lock");

    // Both paths can now open the same store. Only the serving lock prevents
    // the two processes from serving it together.
    drop(ContextDb::create(&real_db).unwrap());
    drop(ContextDb::create(&link_db).expect("the symlink must open the created store"));

    let error = second_lock.expect_err(
        "a second process took the serving lock when the child started on a dangling symlink",
    );
    assert!(
        error.starts_with("serving_lock_held:")
            && error.contains(&format!("(pid {})", child.pid())),
        "expected refusal naming the child at {first_lock_path:?}: {error}"
    );
}

/// Finding 4 (Q2 Quotes in kept memory history): When a kept memory's revision
/// is restored (`applyMemoryRestore` in `packages/plugin/.../history-applier.ts:742`
/// and `packages/dashboard/src-tauri/src/memory_history.rs:842`), the restore
/// records a new `memory_decision_receipts` row with `fact_id = NULL` and copies
/// the restored revision's verbatim chat quotes (`text` and `window`) into
/// `memory_history.evidence_json` and `memory_journal.before_json`/`after_json`
/// under `{"restoredDecisionKey": <key>, "originalEvidence": <spans>}`.
/// `scrub::evidence_rows` misses `fact_id IS NULL` rows, and `scrub::strip_quotes`
/// ignores non-array `evidence`, leaving the deleted chat's verbatim quotes in
/// both `memory_history` and `memory_journal`.
#[tokio::test]
async fn review5_defect_4_completed_delete_removes_chat_quotes_copied_into_restored_memory_history_and_journal(
) {
    use crate::summary::two_pass::applier::{commit_revision, Reservation};
    use crate::summary::two_pass::gates::{AddedClause, Plan, Revision};
    use crate::summary::two_pass::text::EvidenceSpan;

    const QUOTE: &str = "zqrestored_verbatim_chat_quotezq";
    const WINDOW: &str = "surrounding raw chat message around zqrestored_verbatim_chat_quotezq";

    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
    stamp(&conn, RUNNER, HARNESS, GONE, RETIRED);

    conn.execute(
        "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
             normalized_hash, revision, first_seen_at, created_at, updated_at, last_seen_at, status)
         VALUES (501, 'project', ?1, 'swe:naming', 'NAMING', 'Initial rule.', 'h501', 1, 1, 1, 1, 1, 'active')",
        [PROJECT],
    )
    .unwrap();
    let fact_id: i64 = conn
        .query_row(
            "SELECT id FROM memory_pending_facts WHERE publication_id = ?1 LIMIT 1",
            [format!("pub-{GONE}")],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt,
             stage, session_id, harness, carrier, state, request_json, started_at)
         VALUES ('s2-restore-test', ?1, ?2, 1, 'turn_two', ?3, ?4, 'ck-mc', 'replied', '{}', 5)",
        params![PROJECT, format!("pub-{GONE}"), GONE, HARNESS],
    )
    .unwrap();
    conn.execute(
        "UPDATE memory_pending_facts SET state = 'in_flight', fact_attempts = 1, reserved_stage_key = 's2-restore-test'
         WHERE id = ?1",
        [fact_id],
    )
    .unwrap();

    let decision = Revision {
        key: "dec-orig-501".into(),
        action: "edit".into(),
        project: PROJECT.into(),
        workspace: None,
        expected: vec![(501, 1)],
        survivor: 501,
        final_text: "Initial rule. Refined from chat.".into(),
        changes: Vec::new(),
        added: vec![AddedClause {
            text: "Refined from chat.".into(),
            block: 1,
            excerpt: QUOTE.into(),
        }],
        expires: None,
    };
    let spans = vec![EvidenceSpan {
        block_start_ordinal: 1,
        part_index: 0,
        start: 0,
        end: QUOTE.len(),
        text: QUOTE.into(),
        window: WINDOW.into(),
    }];
    let plan = Plan {
        checks: Vec::new(),
        kept: vec![crate::summary::two_pass::gates::Operand {
            id: "[501,1,0]".into(),
            text: "Initial rule.".into(),
        }],
        spans: spans.clone(),
    };
    commit_revision(
        &mut conn,
        &decision,
        &plan,
        fact_id,
        Some(&Reservation {
            stage_key: "s2-restore-test".into(),
            fact_id,
            project: PROJECT.into(),
            attempts: 1,
        }),
        None,
        None,
    )
    .unwrap();

    // Dashboard / plugin `applyMemoryRestore` shape: `fact_id` is NULL and
    // `evidence` embeds `{"restoredDecisionKey": "dec-orig-501", "originalEvidence": spans}`.
    let restore_key = "[\"memory-restore\",\"proj-1\",\"op-restore-1\"]";
    let restore_evidence = json!({
        "restoredDecisionKey": "dec-orig-501",
        "originalEvidence": serde_json::to_value(&spans).unwrap(),
    });
    let restore_decision = json!({
        "version": 1,
        "decisionKey": restore_key,
        "projectPath": PROJECT,
        "writer": "dashboard_restore",
        "operation": "restore",
        "reason": "restore:dec-orig-501",
        "appliedAt": 20,
        "evidence": restore_evidence,
        "sourceIds": [501],
        "survivorId": null,
        "rows": [],
        "restorable": true,
        "refusalReason": null,
    });
    conn.execute(
        "INSERT INTO memory_decision_receipts (decision_key, project_path, fact_id, receipt_json, resolved_at)
         VALUES (?1, ?2, NULL, '{}', 20)",
        params![restore_key, PROJECT],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_history (memory_id, revision, previous_text, after_text, before_json, after_json,
                                     applied_at, reason, evidence_json, source_ids_json, decision_key)
         VALUES (501, 2, 'Initial rule. Refined from chat.', 'Initial rule.', '{}', '{}',
                 20, 'restore:dec-orig-501', ?2, '[501]', ?1)",
        params![restore_key, restore_evidence.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at,
                                     before_json, after_json)
         VALUES (?1, ?2, 'dashboard_restore', '{}', 20, ?3, ?3)",
        params![PROJECT, restore_key, restore_decision.to_string()],
    )
    .unwrap();

    let host = Arc::new(TestHost::new(conn, dir.path()));
    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    super::support_tests::delete_recorded(&retire, RETIRED).await;

    let conn = host.conn.lock().unwrap();
    assert_eq!(
        rows::decided(&conn, GONE)
            .unwrap()
            .map(|(s, _)| s)
            .as_deref(),
        Some("deleted")
    );
    let in_history: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_history WHERE instr(evidence_json, ?1) > 0",
            [QUOTE],
            |r| r.get(0),
        )
        .unwrap();
    let in_journal: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_journal WHERE instr(before_json, ?1) > 0 OR instr(after_json, ?1) > 0",
            [QUOTE],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        (in_history, in_journal),
        (0, 0),
        "deleted chat's verbatim quote survived in restored memory_history ({in_history}) and memory_journal ({in_journal})"
    );
}

/// Finding 5 (Q3 Parked delete): Once a failing delete is parked after 3 starts,
/// `fence::chat_closed_since` stops discarding nightly dreamer runs. However,
/// none of the nightly task queries (`review_user_memories::pending_candidates`,
/// `refresh_primers::promote::candidates_for_promotion`,
/// `reflect_events::read_events`) filters out `retire_chats`, so they read the
/// parked chat's remaining observations, primer candidates, and events into
/// model prompts and promote them into kept memories/primers. Moreover,
/// `scrub::check_closed` checks `r.state IN ('deleting', 'deleted')` (omitting
/// `'parked'`), failing to scrub closing decision checks of a parked chat.
#[tokio::test]
async fn review5_defect_5_parked_delete_does_not_leak_into_nightly_tasks_or_skip_check_closed_scrub(
) {
    const CHECK_SECRET: &str = "zqparked_check_prompt_secretzq";
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());

    // Seed an open decision check in another session (`OTHER`) referencing GONE's fact,
    // which will close AFTER GONE's `memory_pending_facts` is deleted and GONE is parked
    // at `compartments`.
    let fact_id: i64 = conn
        .query_row(
            "SELECT id FROM memory_pending_facts WHERE publication_id = ?1 LIMIT 1",
            [format!("pub-{GONE}")],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO memory_check_attempts (check_key, decision_key, session_id, harness, kind,
             input_hash, request_profile_hash, operand_ids_json, request_json, reply_json, state, started_at)
         VALUES ('chk-open-parked', ?1, ?2, ?3, 'entailment', 'hash-1', 'prof-1', '[]', ?4, ?5, 'in_flight', 5)",
        params![
            json!([PROJECT, fact_id]).to_string(),
            OTHER,
            HARNESS,
            json!({"prompt": CHECK_SECRET}).to_string(),
            json!({"verdicts": [{"id": 1, "verdict": "entailed", "reason": CHECK_SECRET}]}).to_string(),
        ],
    )
    .unwrap();

    assert!(rows::begin_delete(&conn, GONE, AGENT, 1).unwrap());
    // Fail at `compartments` (step 28 of 49): steps 1..27 (`memory_pending_facts` included)
    // succeed and commit, while `compartments`, `primer_candidates`, and `memory_observations`
    // remain stored when the chat is parked after 3 starts. A temporary
    // trigger on the delete's connection: a stored one is a trigger the
    // build does not know, which stops the delete before it starts.
    conn.execute_batch(
        "CREATE TEMP TRIGGER fail_compartments BEFORE DELETE ON compartments
         BEGIN SELECT RAISE(ABORT, 'simulated compartments failure'); END;",
    )
    .unwrap();

    let host = Arc::new(TestHost::new(conn, dir.path()));
    for _ in 0..3 {
        Retire::new(nothing_listed(), Arc::clone(&host))
            .check()
            .await;
    }

    let conn = host.conn.lock().unwrap();
    assert_eq!(
        rows::decided(&conn, GONE)
            .unwrap()
            .map(|(s, _)| s)
            .as_deref(),
        Some("parked")
    );

    // Nightly run 500 starts and finishes after parking: `chat_closed_since` is None.
    crate::retire::fence::mark_run(&conn, 500).unwrap();
    assert_eq!(
        crate::retire::fence::chat_closed_since(&conn, 500).unwrap(),
        None
    );

    // 1. Nightly user-memory review reads the parked chat's remaining observations.
    let obs = crate::dreamer::tasks::review_user_memories::pending_candidates(&conn, 1000).unwrap();
    let leaked_obs = obs.iter().any(|c| c.session == GONE);

    // 2. Nightly primer promotion reads the parked chat's remaining primer candidates.
    let primers = crate::dreamer::tasks::refresh_primers::promote::candidates_for_promotion(
        &conn, PROJECT, 1000,
    )
    .unwrap();
    let leaked_primers = primers.iter().any(|c| c.session == GONE);

    // 3. Closing the other session's decision check fails to scrub because
    // `scrub::check_closed` omits `'parked'` from `r.state IN ('deleting', 'deleted')`.
    conn.execute(
        "UPDATE memory_check_attempts SET state = 'resolved' WHERE check_key = 'chk-open-parked'",
        [],
    )
    .unwrap();
    crate::retire::scrub::check_closed(&conn, "chk-open-parked").unwrap();
    let check_leaked: i64 = conn
        .query_row(
            "SELECT count(*) FROM memory_check_attempts
              WHERE check_key = 'chk-open-parked'
                AND (instr(request_json, ?1) > 0 OR instr(reply_json, ?1) > 0)",
            [CHECK_SECRET],
            |r| r.get(0),
        )
        .unwrap();

    assert!(
        !leaked_obs && !leaked_primers && check_leaked == 0,
        "parked chat leaked into nightly tasks (obs={leaked_obs}, primers={leaked_primers}) and check_closed left {check_leaked} unscrubbed check row(s)"
    );
}

/// Finding 6 (Q1 & Q3): When `ck-mc move-in` runs with `source_runner_entries`
/// and a new target session id (`source_session: GONE -> target: "ses_moved_new"`)
/// concurrently with a retire delete that marked `GONE` `'deleting'` after
/// `refuse_offline`, `move_in::runner::move_in` (`move_in/runner.rs:46-55`)
/// stages and executes `UPDATE <table> SET session_id = 'ses_moved_new'` across
/// `context.db` (unstopped by `BEFORE INSERT`-only fence triggers) BEFORE
/// `refuse_retired` runs in the final fence transaction, and
/// `take_back_if_retired` only clears `sessions.db` — leaving `GONE`'s chat
/// summaries, notes, and observations alive under `"ses_moved_new"` forever.
#[test]
fn review5_defect_6_concurrent_runner_move_in_changing_session_id_takes_back_context_db_rekey() {
    const TARGET_SES: &str = "ses_moved_new_target";
    const SECRET_SUMMARY: &str = "zqrunner_move_in_escaped_summaryzq";

    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("context.db");
    let ses_path = dir.path().join("sessions.db");
    {
        let db = ContextDb::create_for_tests(&ctx_path).unwrap();
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                     start_message_id, end_message_id, title, content, p1, created_at)
                 VALUES (?1, 'opencode', 1, 1, 2, 'm1', 'm2', 'Secret title', ?2, ?2, 10)",
                params![GONE, SECRET_SUMMARY],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO notes (session_id, harness, project_path, type, content, status, created_at, updated_at)
                 VALUES (?1, 'opencode', ?2, 'session', ?3, 'active', 10, 10)",
                params![GONE, PROJECT, SECRET_SUMMARY],
            )
            .unwrap();
            // Retire decides and begins deleting GONE after `refuse_offline` ran,
            // raising all 48 fence triggers before `move_in` executes.
            assert!(rows::begin_delete(conn, GONE, RETIRED, 20).unwrap());
        });
    }

    let store = Store::open(&ses_path).unwrap();
    let request = crate::move_in::MoveRequest {
        session: SessionRef::new("broca", "opencode2", TARGET_SES),
        preset: "head".into(),
        project: Some(Project {
            id: PROJECT.into(),
            root: "/work/proj".into(),
        }),
        model: ModelRef::new("anthropic", "claude-opus-5-5"),
        context_window: 200_000,
        output_reserve: 16_000,
        rules: ProviderRules::new(SignedParts::None, EditCost::Suffix),
        newest: Cursor::new(3, "m3", "digest"),
        now: 100,
        messages: Some(vec![
            crate::move_renumber::HostMessage {
                mid: "m1".into(),
                source_mid: None,
                merged_into: None,
                entry: Some(1),
                source_entry: Some(Some(1)),
                finished_summary: false,
                added: false,
                numbers: Vec::new(),
                pi: None,
                parts: Vec::new(),
                source_parts: None,
            },
            crate::move_renumber::HostMessage {
                mid: "m2".into(),
                source_mid: None,
                merged_into: None,
                entry: Some(2),
                source_entry: Some(Some(2)),
                finished_summary: false,
                added: false,
                numbers: Vec::new(),
                pi: None,
                parts: Vec::new(),
                source_parts: None,
            },
            crate::move_renumber::HostMessage {
                mid: "m3".into(),
                source_mid: None,
                merged_into: None,
                entry: Some(3),
                source_entry: Some(Some(3)),
                finished_summary: false,
                added: false,
                numbers: Vec::new(),
                pi: None,
                parts: Vec::new(),
                source_parts: None,
            },
        ]),
        source_harness: Some("opencode".into()),
        source_session: Some(GONE.into()),
        source_runner_entries: true,
        tag_floor: None,
        before_newest: None,
        source_memories: None,
    };

    let result = crate::move_in::move_in(
        ContextDb::open(&ctx_path).unwrap(),
        &store,
        &crate::config::Config::Fixed(Box::default()),
        &request,
    );
    assert!(
        result.is_err(),
        "expected move_in to refuse retired session"
    );

    // Retire now runs `delete_session` + `finish_delete` for GONE to completion.
    let mut conn = crate::sqlite_checkpoint::open_context(&ctx_path, Default::default()).unwrap();
    crate::retire::delete::delete_session(
        &mut conn,
        crate::retire::delete::Target {
            session: GONE,
            agent: RETIRED,
        },
    )
    .unwrap();
    rows::finish_delete(&conn, GONE, 30).unwrap();

    let escaped: i64 = conn
        .query_row(
            "SELECT (SELECT count(*) FROM compartments WHERE instr(content, ?1) > 0)
                  + (SELECT count(*) FROM notes WHERE instr(content, ?1) > 0)",
            [SECRET_SUMMARY],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        escaped, 0,
        "runner move-in re-keyed {GONE}'s chat data to {TARGET_SES} before refuse_retired and left {escaped} row(s) behind after retire finished"
    );
}

/// Finding 7 (Q3 & Q5): Can the store's fence guard (and nightly dreamer write
/// discard) be left standing forever?
/// - Part A: Without daemon restarts, `at_start` is `false` on every subsequent
///   round (`retire/mod.rs:284,320`), so a failing delete never increments
///   `failed_starts` and never parks.
/// - Part B: Across restarts, `rows::failed_at_start` (`rows.rs:335`) resets
///   `failed_starts` to 1 whenever `last_error IS ?2` differs, so any varying
///   error detail (e.g. attempt counter / PID / path / alternating errors)
///   resets `failed_starts = 1` at every start and never parks.
#[tokio::test(start_paused = true)]
async fn review5_defect_7_failing_delete_without_restarts_or_with_varying_error_detail_eventually_parks(
) {
    // Part A: 10 rounds in one long-lived process without restarts.
    let dir_a = tempfile::tempdir().unwrap();
    let conn_a = store(dir_a.path());
    assert!(seed_session(&conn_a, GONE, HARNESS, 1).is_empty());
    assert!(rows::begin_delete(&conn_a, GONE, AGENT, 1).unwrap());
    // The failing triggers are temporary ones on the delete's connection: a
    // stored trigger is one the build does not know, which stops the delete
    // before it starts.
    conn_a
        .execute_batch(
            "CREATE TEMP TRIGGER stuck_a BEFORE DELETE ON compartments
             BEGIN SELECT RAISE(ABORT, 'persistent error'); END;",
        )
        .unwrap();
    let host_a = Arc::new(TestHost::new(conn_a, dir_a.path()));
    let retire_a = Retire::new(nothing_listed(), Arc::clone(&host_a));
    // In-process retries are spaced (a minute, then ten): rounds come with
    // the clock moved on between them, as the module's own timer would.
    for _ in 0..10 {
        retire_a.check().await;
        tokio::time::advance(std::time::Duration::from_secs(601)).await;
    }
    let state_a = rows::decided(&host_a.conn.lock().unwrap(), GONE)
        .unwrap()
        .map(|(s, _)| s);

    // Part B: 6 consecutive module restarts where the error text varies per start.
    let dir_b = tempfile::tempdir().unwrap();
    let conn_b = store(dir_b.path());
    assert!(seed_session(&conn_b, GONE, HARNESS, 1).is_empty());
    assert!(rows::begin_delete(&conn_b, GONE, AGENT, 1).unwrap());
    let host_b = Arc::new(TestHost::new(conn_b, dir_b.path()));
    for start_num in 1..=6 {
        host_b
            .conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "DROP TRIGGER IF EXISTS temp.stuck_b;
                 CREATE TEMP TRIGGER stuck_b BEFORE DELETE ON compartments
                 BEGIN SELECT RAISE(ABORT, 'disk I/O error at pid {}'); END;",
                1000 + start_num
            ))
            .unwrap();
        Retire::new(nothing_listed(), Arc::clone(&host_b))
            .check()
            .await;
    }
    let state_b = rows::decided(&host_b.conn.lock().unwrap(), GONE)
        .unwrap()
        .map(|(s, _)| s);

    assert!(
        state_a.as_deref() == Some("parked") && state_b.as_deref() == Some("parked"),
        "fence left standing forever: without restarts state={state_a:?}, with varying error across 6 starts state={state_b:?}"
    );
}

/// Finding 8 (Q6): A real earlier-114 store (exact DDL of `86fb8ffe00`:
/// `session_agent` with `gone_seen_at`, old `retire_chats` without `retire_refs`
/// and with the old `reason` CHECK constraint, plus `retire_agents`) is NOT
/// refused by name:
/// - `ContextDb::open` and `settle_retire_fence` succeed silently;
/// - `Retire::check()` fails in `rows::replace_refs` (`"no such table: retire_refs"`)
///   before `decide::unknown_tables` is ever reached, never naming the tables
///   or recording `store_not_known`;
/// - even `Retire::delete_chat` fails old `retire_chats`'s `reason` CHECK before
///   logging `unknown_tables`;
/// - `ck-mc doctor` reports zero findings on the store.
#[tokio::test(start_paused = true)]
async fn review5_defect_8_real_earlier_shape_of_schema_114_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("context.db");
    // Build an exact 113 store, then apply the 114 DDL that creates `retire_agents`.
    drop(crate::context_migrations::tests_114::store_at_113(&db_path));
    {
        let conn = Connection::open(&db_path).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 113);
        conn.execute_batch(
            "CREATE TABLE session_agent (
                 runner TEXT NOT NULL,
                 harness TEXT NOT NULL,
                 session TEXT NOT NULL,
                 agent_id TEXT NOT NULL CHECK (length(trim(agent_id)) > 0),
                 role TEXT NOT NULL CHECK (role IN ('head', 'delegated')),
                 first_seen_at INTEGER NOT NULL,
                 gone_seen_at INTEGER,
                 PRIMARY KEY (runner, harness, session)
             );
             CREATE TABLE retire_chats (
                 session TEXT PRIMARY KEY CHECK (length(trim(session)) > 0),
                 agent_id TEXT NOT NULL CHECK (length(trim(agent_id)) > 0),
                 state TEXT NOT NULL CHECK (state IN ('deleting', 'deleted', 'left_stored')),
                 reason TEXT CHECK (
                     (state = 'left_stored' AND reason IS NOT NULL AND reason IN
                         ('stamp_other_agent', 'row_other_agent', 'harness_not_attributed', 'unknown_table'))
                     OR (state <> 'left_stored' AND reason IS NULL)),
                 state_at INTEGER NOT NULL,
                 fenced_writes INTEGER NOT NULL DEFAULT 0,
                 discards TEXT
             );
             CREATE TABLE retire_agents (
                 agent_id TEXT PRIMARY KEY CHECK (length(trim(agent_id)) > 0),
                 settled_at INTEGER NOT NULL
             );
             INSERT INTO schema_migrations(version, description, applied_at)
             VALUES (114, 'which agent each session belongs to', 1);",
        )
        .unwrap();
    }

    // 1. Does ContextDb::open refuse it?
    let opened_db = ContextDb::open(&db_path);
    let open_refused_by_name = opened_db.as_ref().is_err_and(|e| {
        e.contains("retire_agents") || e.contains("session_agent") || e.contains("retire_chats")
    });

    // 2. If it opened, does Retire::check() log the unknown table names?
    let log = crate::test_log::capture();
    if let Ok(db) = opened_db {
        let _ = crate::settle_retire_fence(&db);
        drop(db);
        let conn = Connection::open(&db_path).unwrap();
        let host = Arc::new(TestHost::new(conn, dir.path()));
        let listed = Listed::with([complete(
            vec![opened(RETIRED, RETIRED, HARNESS, GONE)],
            true,
        )]);
        let retire = Retire::new(listed, Arc::clone(&host));
        retire.check().await;
        tokio::time::advance(REPEAT_AFTER).await;
        retire.check().await;
    }
    let logged = log.text();
    let named_in_log = logged.contains("retire_agents") && logged.contains("session_agent");

    assert!(
        open_refused_by_name || named_in_log,
        "real earlier-114 store (86fb8ffe00) was neither refused on open nor named in retire logs; log was: {logged}"
    );
}

/// Finding 9 (Q1 Lesser Faults — retired chats left stored forever):
/// - Part A: When Entorhinal answers `caught_up: false` right after restart (or
///   a transient `Listing::Unknown` timeout), `Retire::decide` forgets sightings
///   and calls `schedule(false)` (or returns early in `unknown()`), spawning NO
///   retry timer. Once Entorhinal finishes catching up with no new agent event,
///   `Retire` never wakes again until restart.
/// - Part B: In a chain of two merges (`agent-a1 -> agent-a2 -> agent-retired`),
///   Entorhinal's `agent.retired_chats` returns `agent_id = "agent-a1"` and
///   `retired_agent_id = "agent-retired"` (Sample 5), omitting intermediate
///   `"agent-a2"`. If `ck-mc` first ran `Setup` while `"agent-a2"` owned the
///   chat, `session_agent` holds `"agent-a2"`, and `round::judge` permanently
///   leaves the retired chat stored as `record_disagrees`.
#[tokio::test(start_paused = true)]
async fn review5_defect_9_lesser_faults_not_caught_up_without_new_signal_and_two_merge_intermediate_setup_stamp(
) {
    // Part A: `run()` spawned at startup sees `caught_up: false` once, then
    // Entorhinal is `caught_up: true` 2 s later with no further `bump()`.
    let dir_a = tempfile::tempdir().unwrap();
    let conn_a = store(dir_a.path());
    assert!(seed_session(&conn_a, GONE, HARNESS, 1).is_empty());
    let host_a = Arc::new(TestHost::new(conn_a, dir_a.path()));
    let listed_a = Listed::with([
        complete(vec![opened(RETIRED, RETIRED, HARNESS, GONE)], false),
        complete(vec![opened(RETIRED, RETIRED, HARNESS, GONE)], true),
    ]);
    let deleted = Arc::new(tokio::sync::Notify::new());
    *host_a.after_write.lock().unwrap() = Some(Box::new({
        let deleted = Arc::clone(&deleted);
        move |host| {
            if rows::decided(&host.conn.lock().unwrap(), GONE)
                .unwrap()
                .is_some_and(|(state, _)| state == "deleted")
            {
                deleted.notify_one();
            }
        }
    }));
    let retire_a = Retire::new(listed_a, Arc::clone(&host_a));
    let runner_task = tokio::spawn(retire_a.run());
    // Let only the worker's timers wake the next rounds; the writer signals
    // once the durable decision is visible, not when a delete merely starts.
    let finished = tokio::time::timeout(REPEAT_AFTER * 5, deleted.notified()).await;
    runner_task.abort();
    assert!(runner_task.await.unwrap_err().is_cancelled());
    finished.expect(
        "retire must retry a not-caught-up list without another marker and finish deleting",
    );
    let deleted_after_catchup = rows::decided(&host_a.conn.lock().unwrap(), GONE)
        .unwrap()
        .is_some_and(|(s, _)| s == "deleted");

    // Part B: Two-merge chain `agent-a1 -> agent-a2 -> RETIRED` where `Setup`
    // ran under intermediate `"agent-a2"`.
    let dir_b = tempfile::tempdir().unwrap();
    let conn_b = store(dir_b.path());
    assert!(seed_session(&conn_b, GONE, HARNESS, 1).is_empty());
    stamp(&conn_b, RUNNER, HARNESS, GONE, "agent-a2");
    let host_b = Arc::new(TestHost::new(conn_b, dir_b.path()));
    let listed_b = Listed::with([complete(
        vec![opened(RETIRED, "agent-a1", HARNESS, GONE)],
        true,
    )]);
    let retire_b = Retire::new(listed_b, Arc::clone(&host_b));
    retire_b.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire_b.check().await;
    let state_b = rows::decided(&host_b.conn.lock().unwrap(), GONE).unwrap();

    assert!(
        deleted_after_catchup,
        "a retired chat was left stored after a start whose first read was not caught up"
    );
    // A record naming the middle agent of a two-merge chain leaves the chat
    // stored: Entorhinal's list names only the first and last agent. This is
    // a stated limit (left stored is the safe direction), counted by ck
    // doctor.
    let conn_b = host_b.conn.lock().unwrap();
    assert_eq!(
        state_b.map(|(state, _)| state).as_deref(),
        Some("left_stored")
    );
    let reason: Option<String> = conn_b
        .query_row(
            "SELECT reason FROM retire_chats WHERE session = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reason.as_deref(), Some(round::RECORD_DISAGREES));
}

// ============================================================================
// VERIFICATION CONTROLS (passing on 5d85a2285a: sound paths, byte scans,
// statement counts, migration 114 shape equality, and earlier sound claims)
// ============================================================================

/// Q1 Control: Five conditions, paging changes between pages, transport errors
/// (truncated page, repeated/cycling cursor, > MAX_PAGES, unknown members,
/// reply for another RPC), and malformed ids.
#[tokio::test(start_paused = true)]
async fn review5_control_q1_five_conditions_paging_and_transport_guards() {
    // 1. Paged list where page 1 has `also_held_by: []` and page 2 adds a second
    // entry for `GONE` with `also_held_by` non-empty -> `HELD_BY_ANOTHER`.
    {
        let dir = tempfile::tempdir().unwrap();
        let conn = store(dir.path());
        assert!(seed_session(&conn, GONE, HARNESS, 1).is_empty());
        let host = Arc::new(TestHost::new(conn, dir.path()));
        let two_entries = read_pages(|cursor| async move {
            match cursor.as_deref() {
                None => Ok(Page {
                    chats: vec![opened(RETIRED, RETIRED, "broca", GONE)],
                    next_cursor: Some("p2".into()),
                    caught_up: true,
                }),
                Some(_) => Ok(Page {
                    chats: vec![held_by(
                        opened(RETIRED, RETIRED, HARNESS, GONE),
                        LIVE_AGENT,
                        "opencode",
                    )],
                    next_cursor: None,
                    caught_up: true,
                }),
            }
        })
        .await;
        let retire = Retire::new(Listed::with([two_entries]), Arc::clone(&host));
        retire.check().await;
        tokio::time::advance(REPEAT_AFTER).await;
        retire.check().await;
        let conn = host.conn.lock().unwrap();
        assert_eq!(count_summaries(&conn, GONE, HARNESS), 1);
        assert_eq!(
            conn.query_row(
                "SELECT reason FROM retire_chats WHERE session = ?1",
                [GONE],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            round::HELD_BY_ANOTHER
        );
    }

    // 2. Transport: truncated page, reply for another request (`agent.resolve`,
    // `agent.list`, `context.session`), empty/blank agent ids, cycling cursor,
    // and > MAX_PAGES all become `Err` / `Listing::Unknown`.
    for bad_reply in [
        b"{\"result\":{\"caught_up\":true,\"chats\":[".as_slice(),
        br#"{"result":{"status":"retired","agent_id":"a1","gone":{"reason":"deleted"}}}"#
            .as_slice(),
        br#"{"result":{"agents":[],"gone":[],"incarnation":"1","generation":1}}"#.as_slice(),
        br#"{"result":{"profile":{"state":"resolved"}}}"#.as_slice(),
    ] {
        assert!(decode_page(bad_reply).is_err());
    }
    let cycle = read_pages(|cursor| async move {
        let next = match cursor.as_deref() {
            None => Some("c1".into()),
            Some("c1") => Some("c2".into()),
            _ => Some("c1".into()),
        };
        Ok(Page {
            chats: vec![opened(RETIRED, RETIRED, HARNESS, GONE)],
            next_cursor: next,
            caught_up: true,
        })
    })
    .await;
    assert!(matches!(cycle, Listing::Unknown(_)));

    let too_many = read_pages(|cursor| async move {
        let n: usize = cursor
            .as_deref()
            .and_then(|c| c.strip_prefix('c'))
            .map_or(0, |s| s.parse().unwrap());
        Ok(Page {
            chats: Vec::new(),
            next_cursor: Some(format!("c{}", n + 1)),
            caught_up: true,
        })
    })
    .await;
    assert!(matches!(too_many, Listing::Unknown(why) if why.contains(&MAX_PAGES.to_string())));
}

/// Q2 Control: Multi-agent, multi-chat store byte scan across both `context.db`
/// and `sessions.db`, FTS5 segment data vs B-tree freed pages (`secure_delete`),
/// direct `commit_revision` quotes, person observations, memories, and sibling chats.
#[tokio::test]
async fn review5_control_q2_multi_agent_delete_file_bytes_and_sibling_preservation() {
    use crate::summary::two_pass::applier::{commit_revision, Reservation};
    use crate::summary::two_pass::gates::{AddedClause, Plan, Revision};
    use crate::summary::two_pass::text::EvidenceSpan;

    const FTS_WORD: &str = "zqftsdeletedwordzq";
    const RECALL_WORD: &str = "zqrecallsecuredeletedzq";
    const COMP_WORD: &str = "zqcompartmentbtreewordzq";
    const STATE_WORD: &str = "zqsessionsdbstatetextzq";
    const GONE_QUOTE: &str = "zqgonehistoryquotezq";
    const OTHER_QUOTE: &str = "zqotherhistoryquotezq";
    const PERSON_NOTE: &str = "zqpersonreflectionnotezq";
    const SIBLING: &str = "ses_retired_unlisted_sibling";

    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("context.db");
    let ses_path = dir.path().join("sessions.db");
    let mut conn = store(dir.path());
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    add_legacy_tables(&conn);

    // Seed three sessions: GONE (retired, listed), SIBLING (retired, NOT listed), OTHER (live).
    for ses in [GONE, SIBLING, OTHER] {
        assert!(seed_session(&conn, ses, HARNESS, 2).is_empty());
    }
    stamp(&conn, RUNNER, HARNESS, GONE, RETIRED);
    stamp(&conn, RUNNER, HARNESS, SIBLING, RETIRED);
    stamp(&conn, RUNNER, HARNESS, OTHER, LIVE_AGENT);

    // Seed recalls with `secure_delete = 1` during insert so page splits leave no pre-delete copy,
    // then restore default `secure_delete = 0`.
    conn.pragma_update(None, "secure_delete", 1).unwrap();
    for i in 0..20 {
        conn.execute(
            "INSERT INTO recalls VALUES (?1, ?2, ?3, 1)",
            params![i, GONE, format!("{RECALL_WORD} {i} {}", "r".repeat(120))],
        )
        .unwrap();
    }
    conn.pragma_update(None, "secure_delete", 0).unwrap();

    // Seed FTS5 message text and ordinary B-tree compartment text for GONE.
    conn.execute(
        "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
         VALUES (?1, 500, 'm-fts-500', 'user', ?2)",
        params![GONE, FTS_WORD],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid)
         VALUES (?1, 500, last_insert_rowid())",
        [GONE],
    )
    .unwrap();
    conn.execute(
        "UPDATE compartments SET content = ?2, p1 = ?2 WHERE session_id = ?1",
        params![GONE, COMP_WORD],
    )
    .unwrap();

    // Seed person note from `reflect-events` (keyed to dreamer child, kept by design).
    conn.execute(
        "INSERT INTO memory_observations (content, proposed_category, session_id, project_id, created_at)
         VALUES (?1, 'mc:user-unsorted', 'dreamer-reflect-child', ?2, 10)",
        params![PERSON_NOTE, PROJECT],
    )
    .unwrap();

    // Seed kept project memory 701 revised first by GONE (`GONE_QUOTE`), then by OTHER (`OTHER_QUOTE`).
    conn.execute(
        "INSERT INTO memories (id, level, owner_id, category, origin_category, content,
             normalized_hash, revision, first_seen_at, created_at, updated_at, last_seen_at, status)
         VALUES (701, 'project', ?1, 'swe:naming', 'NAMING', 'Base.', 'h701', 1, 1, 1, 1, 1, 'active')",
        [PROJECT],
    )
    .unwrap();
    for (idx, (ses, quote, expected_rev, final_text)) in [
        (1i64, (GONE, GONE_QUOTE, 1i64, "Base. Clause A.")),
        (
            2i64,
            (OTHER, OTHER_QUOTE, 2i64, "Base. Clause A. Clause B."),
        ),
    ] {
        let fid: i64 = conn
            .query_row(
                "SELECT id FROM memory_pending_facts WHERE publication_id = ?1 LIMIT 1",
                [format!("pub-{ses}")],
                |r| r.get(0),
            )
            .unwrap();
        let skey = format!("s2-q2-{idx}");
        conn.execute(
            "INSERT INTO memory_stage_attempts (stage_key, project_path, publication_id, run_attempt,
                 stage, session_id, harness, carrier, state, request_json, started_at)
             VALUES (?1, ?2, ?3, 1, 'turn_two', ?4, ?5, 'ck-mc', 'replied', '{}', 5)",
            params![skey, PROJECT, format!("pub-{ses}"), ses, HARNESS],
        )
        .unwrap();
        conn.execute(
            "UPDATE memory_pending_facts SET state = 'in_flight', fact_attempts = 1, reserved_stage_key = ?2
             WHERE id = ?1",
            params![fid, skey],
        )
        .unwrap();
        commit_revision(
            &mut conn,
            &Revision {
                key: format!("dec-q2-{idx}"),
                action: "edit".into(),
                project: PROJECT.into(),
                workspace: None,
                expected: vec![(701, expected_rev)],
                survivor: 701,
                final_text: final_text.into(),
                changes: Vec::new(),
                added: vec![AddedClause {
                    text: "Clause.".into(),
                    block: 1,
                    excerpt: quote.into(),
                }],
                expires: None,
            },
            &Plan {
                checks: Vec::new(),
                kept: Vec::new(),
                spans: vec![EvidenceSpan {
                    block_start_ordinal: 1,
                    part_index: 0,
                    start: 0,
                    end: quote.len(),
                    text: quote.into(),
                    window: format!("window around {quote}"),
                }],
            },
            fid,
            Some(&Reservation {
                stage_key: skey,
                fact_id: fid,
                project: PROJECT.into(),
                attempts: 1,
            }),
            None,
            None,
        )
        .unwrap();
    }

    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();

    // Snapshot OTHER, SIBLING, memories, primers, smart notes, and person notes before deleting GONE.
    let snapshot_kept = |c: &Connection| -> Vec<String> {
        c.prepare(
            "SELECT 'comp:' || session_id || ':' || sequence || ':' || content FROM compartments WHERE session_id <> ?1
             UNION ALL SELECT 'mem:' || id || ':' || revision || ':' || content FROM memories
             UNION ALL SELECT 'obs:' || session_id || ':' || content FROM memory_observations WHERE session_id <> ?1
             ORDER BY 1",
        )
        .unwrap()
        .query_map([GONE], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    };
    let kept_before = snapshot_kept(&conn);

    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, GONE));
    keep_state(&host.store, &SessionRef::new(RUNNER, HARNESS, OTHER));
    // Seed a distinct state_texts entry in `sessions.db` for GONE.
    {
        let sconn = Connection::open(&ses_path).unwrap();
        sconn
            .execute(
                "INSERT INTO state_texts (id, text) VALUES ('st-gone', ?1)",
                [STATE_WORD],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO state_text_refs (runner, harness, session, id) VALUES (?1, ?2, ?3, 'st-gone')",
                params![RUNNER, HARNESS, GONE],
            )
            .unwrap();
        sconn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    let retire = Retire::new(nothing_listed(), Arc::clone(&host));
    let named = BTreeSet::from([RETIRED.to_owned()]);
    let done = retire.delete_chat(RETIRED, GONE, &named).await.unwrap();
    assert_eq!(done, crate::retire::Done::Deleted);

    {
        let conn = host.conn.lock().unwrap();
        assert_eq!(
            snapshot_kept(&conn),
            kept_before,
            "sibling/live/memory/person rows changed"
        );

        // Quotes: GONE_QUOTE removed; OTHER_QUOTE untouched.
        let gone_q: i64 = conn
            .query_row(
                "SELECT (SELECT count(*) FROM memory_history WHERE instr(evidence_json, ?1) > 0)
                      + (SELECT count(*) FROM memory_journal WHERE instr(before_json, ?1) > 0 OR instr(after_json, ?1) > 0)",
                [GONE_QUOTE],
                |r| r.get(0),
            )
            .unwrap();
        let other_q: i64 = conn
            .query_row(
                "SELECT (SELECT count(*) FROM memory_history WHERE instr(evidence_json, ?1) > 0)
                      + (SELECT count(*) FROM memory_journal WHERE instr(before_json, ?1) > 0 OR instr(after_json, ?1) > 0)",
                [OTHER_QUOTE],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gone_q, 0);
        assert_eq!(other_q, 2);

        // FTS5 segment blocks (`message_history_fts_data`): 0 blocks contain `FTS_WORD`.
        let fts_seg: i64 = conn
            .query_row(
                "SELECT count(*) FROM message_history_fts_data WHERE instr(CAST(block AS TEXT), ?1) > 0",
                [FTS_WORD],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_seg, 0, "FTS5 secure-delete left term in segment data");

        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    drop(retire);
    drop(host);
    {
        let sconn = Connection::open(&ses_path).unwrap();
        sconn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    let has_bytes = |path: &std::path::Path, needle: &str| -> bool {
        std::fs::read(path)
            .map(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            .unwrap_or(false)
    };
    // `recalls` had `PRAGMA secure_delete = 1` around its delete -> 0 bytes in context.db.
    assert!(
        !has_bytes(&ctx_path, RECALL_WORD),
        "RECALL_WORD remained in context.db despite secure_delete = 1"
    );
    // Ordinary B-tree tables (`compartments`, `message_history_fts_content`, `memory_history`
    // pre-update cell, and `sessions.db` `state_texts`) run under default `secure_delete = 0`:
    // record exact freed-page presence before VACUUM and confirm VACUUM clears 100% of them.
    let freed_before_vacuum = (
        has_bytes(&ctx_path, COMP_WORD),
        has_bytes(&ctx_path, FTS_WORD),
        has_bytes(&ctx_path, GONE_QUOTE),
        has_bytes(&ses_path, STATE_WORD),
    );
    eprintln!(
        "Q2-BYTES before VACUUM (freed B-tree pages under default secure_delete=0): comp={}, fts_content={}, history_old_cell={}, sessions_state={}",
        freed_before_vacuum.0, freed_before_vacuum.1, freed_before_vacuum.2, freed_before_vacuum.3
    );
    crate::sqlite_checkpoint::open_context(&ctx_path, Default::default())
        .unwrap()
        .execute_batch("VACUUM;")
        .unwrap();
    Connection::open(&ses_path)
        .unwrap()
        .execute_batch("VACUUM;")
        .unwrap();
    assert!(!has_bytes(&ctx_path, COMP_WORD));
    assert!(!has_bytes(&ctx_path, FTS_WORD));
    assert!(!has_bytes(&ctx_path, GONE_QUOTE));
    assert!(!has_bytes(&ses_path, STATE_WORD));
    assert!(has_bytes(&ctx_path, OTHER_QUOTE));
    assert!(has_bytes(&ctx_path, PERSON_NOTE));

    // The FTS5 `secure-delete` option after a delete interrupted right after the last
    // `message_history_fts` batch commits: it is turned off on the way out of the step,
    // and a resume that finds the step done turns it off too, so it is never left on.
    {
        let dir2 = tempfile::tempdir().unwrap();
        let mut conn2 = store(dir2.path());
        seed_messages(&conn2, GONE, HARNESS, 1);
        conn2
            .execute(
                "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state (id, watermark_rowid, completed, updated_at) VALUES (1, 0, 1, 0)",
                [],
            )
            .unwrap();
        // Batch 1 deletes GONE's single `message_history_fts` row (`Writer::limit` starts at 1).
        crate::retire::delete::interrupt::after(1);
        let first_try =
            crate::retire::delete::delete_session(&mut conn2, everything(HARNESS, GONE));
        crate::retire::delete::interrupt::clear();
        assert!(first_try.is_err());
        crate::retire::delete::delete_session(&mut conn2, everything(HARNESS, GONE)).unwrap();
        let fts_sd: Option<i64> = conn2
            .query_row(
                "SELECT CAST(v AS INTEGER) FROM message_history_fts_config WHERE k = 'secure-delete'",
                [],
                |r| r.get(0),
            )
            .ok();
        eprintln!("Q2-FTS-CONFIG after crash post-FTS-batch + resume: secure-delete={fts_sd:?}");
        assert_eq!(fts_sd, Some(0));
    }
}

/// Q3 & Q4 Control: Interruption across stores, openability/serving of other
/// chats while `deleting` or `parked`, and moved-chat journal states (`Aborted`,
/// `Imported`, `Released` while live vs retired).
#[tokio::test(start_paused = true)]
async fn review5_control_q3_q4_interruption_serving_and_moved_journal_states() {
    // 1. Journal `Aborted` and `Imported` (staged, not activated) never match an
    // unopened retired ref; `Released` (moved away again) is untouched while the
    // Alfonso is live (not in `agent.retired_chats`), and deleted locally + queued
    // for `session.discard` when the Alfonso IS retired.
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    assert!(seed_session(&conn, "ses_aborted", "pi", 1).is_empty());
    assert!(seed_session(&conn, "ses_staged", "pi", 1).is_empty());
    assert!(seed_session(&conn, "ses_moved_away", "pi", 1).is_empty());
    stamp(&conn, RUNNER, "pi", "ses_moved_away", RETIRED);

    let journal = Journal::in_memory();
    let mk_prep = |r: &str, s: &str| Prepared {
        ref_kind: "pi-session".into(),
        reference: r.into(),
        runner: RUNNER.into(),
        harness: "pi".into(),
        session: s.into(),
        session_ref: format!("sref-{s}"),
        start: 0,
        end: 10,
        digest: "d".repeat(64),
        body: "b".repeat(64),
    };
    journal
        .change(|c| {
            c.cuts.insert(
                "cut-aborted".into(),
                Cut {
                    step: Step::Aborted,
                    imported: vec![mk_prep("ref-aborted", "ses_aborted")],
                    ..Cut::default()
                },
            );
            c.cuts.insert(
                "cut-staged".into(),
                Cut {
                    step: Step::Imported,
                    imported: vec![mk_prep("ref-staged", "ses_staged")],
                    ..Cut::default()
                },
            );
            c.cuts.insert(
                "cut-moved-in".into(),
                Cut {
                    step: Step::Activated,
                    imported: vec![mk_prep("ref-moved-away", "ses_moved_away")],
                    ..Cut::default()
                },
            );
            c.session_mut(RUNNER, "pi", "ses_moved_away").released = Some(Released {
                cut: "cut-moved-out".into(),
                holder: "author-2".into(),
                holder_box: Some("box-2".into()),
                archive: None,
            });
        })
        .unwrap();

    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(
        &host.store,
        &SessionRef::new(RUNNER, "pi", "ses_moved_away"),
    );
    *host.imports.lock().unwrap() = journal.activated_imports();

    let listed = Listed::with([complete(
        vec![
            unopened(RETIRED, "pi-session", "ref-aborted"),
            unopened(RETIRED, "pi-session", "ref-staged"),
            unopened(RETIRED, "pi-session", "ref-moved-away"),
        ],
        true,
    )]);
    let retire = Retire::new(listed, Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;

    let conn = host.conn.lock().unwrap();
    assert_eq!(count_summaries(&conn, "ses_aborted", "pi"), 1);
    assert_eq!(count_summaries(&conn, "ses_staged", "pi"), 1);
    assert_eq!(count_summaries(&conn, "ses_moved_away", "pi"), 0);
    assert_eq!(
        rows::pending_discards(&conn).unwrap().len(),
        1,
        "released retired chat queues Engram session.discard"
    );
}

/// Q5 Control: Exact SQL statement, transaction, and RPC counts when nobody is
/// retired (per start, per round/signal, per session start/request, per message,
/// per nightly run), plus demonstrating the 2-round startup wake when the
/// `"agents"` bus snapshot arrives after `Retire::run` starts its first round.
#[tokio::test]
async fn review5_control_q5_exact_statement_and_call_counts_when_nobody_is_retired() {
    #[derive(Clone, Default)]
    struct IdleRunner;
    impl RunnerClient for IdleRunner {
        async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
            Ok(ReadPage::new(vec![], Head::new()))
        }
        async fn apply_view(
            &self,
            _: &SessionRef,
            _: ApplyViewRequest,
        ) -> Result<ApplyViewAnswer, ClientError> {
            Ok(ApplyViewAnswer::Accepted)
        }
        async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
            Ok(AppliedViewAnswer::default())
        }
        async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
            Err(ClientError::new("unused"))
        }
        async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
            Err(ClientError::new("unused"))
        }
        async fn child_result(
            &self,
            _: &Child,
            _: RunResultRequest,
        ) -> Result<RunResult, ClientError> {
            Err(ClientError::new("unused"))
        }
    }
    impl Router for IdleRunner {
        async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
            unreachable!()
        }
        async fn report(&self, _: ReportRequest) {}
    }

    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("context.db");
    let ses_path = dir.path().join("sessions.db");
    drop(ContextDb::create_for_tests(&ctx_path).unwrap());

    // 1. Count SQL actions in `settle_retire_fence` at startup.
    let select_count = Arc::new(AtomicUsize::new(0));
    let write_count = Arc::new(AtomicUsize::new(0));
    let txn_count = Arc::new(AtomicUsize::new(0));
    {
        let mut conn =
            crate::sqlite_checkpoint::open_context(&ctx_path, Default::default()).unwrap();
        let (sc, wc, tc) = (
            Arc::clone(&select_count),
            Arc::clone(&write_count),
            Arc::clone(&txn_count),
        );
        let _ = conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
            match ctx.action {
                rusqlite::hooks::AuthAction::Select => {
                    sc.fetch_add(1, Ordering::SeqCst);
                }
                rusqlite::hooks::AuthAction::Transaction {
                    operation: rusqlite::hooks::TransactionOperation::Begin,
                } => {
                    tc.fetch_add(1, Ordering::SeqCst);
                }
                rusqlite::hooks::AuthAction::Insert { .. }
                | rusqlite::hooks::AuthAction::Update { .. }
                | rusqlite::hooks::AuthAction::Delete { .. }
                | rusqlite::hooks::AuthAction::DropTrigger { .. }
                | rusqlite::hooks::AuthAction::CreateTrigger { .. } => {
                    wc.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            rusqlite::hooks::Authorization::Allow
        }));
        let settled = crate::context_migrations::retire_114::settle(&mut conn).unwrap();
        assert_eq!(
            settled,
            crate::context_migrations::retire_114::Fence::Dropped
        );
        let _ = conn.authorizer(
            None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
        );
    }
    assert_eq!(
        (
            txn_count.load(Ordering::SeqCst),
            select_count.load(Ordering::SeqCst),
            write_count.load(Ordering::SeqCst)
        ),
        // 1 BEGIN IMMEDIATE transaction, 4 SELECT authorizations (outer +
        // EXISTS + sqlite_schema, and since this check the read of the
        // search index's secure-delete setting, reset when a cut-off delete
        // left it on), 0 writes
        (1, 4, 0),
        "settle_retire_fence counts"
    );

    // 2. Count SQL statements and RPCs in one `Retire::check()` round with nobody retired.
    let round_selects = Arc::new(AtomicUsize::new(0));
    let round_writes = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(TestHost::new(
        Connection::open(&ctx_path).unwrap(),
        dir.path(),
    ));
    {
        // Count the round, not the test fixture's temporary metadata guard.
        let mut conn = host.conn.lock().unwrap();
        let (rs, rw) = (Arc::clone(&round_selects), Arc::clone(&round_writes));
        let _ = conn.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
            match ctx.action {
                rusqlite::hooks::AuthAction::Select => {
                    rs.fetch_add(1, Ordering::SeqCst);
                }
                rusqlite::hooks::AuthAction::Insert { .. }
                | rusqlite::hooks::AuthAction::Update { .. }
                | rusqlite::hooks::AuthAction::Delete { .. } => {
                    rw.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            rusqlite::hooks::Authorization::Allow
        }));
    }
    let listed = Arc::new(Listed::default());
    let retire = Retire::new(Arc::clone(&listed), Arc::clone(&host));
    retire.check().await;
    assert_eq!(listed.reads(), 1, "1 agent.retired_chats call per round");
    // The first round of a start also reads every table's columns once (the
    // store-known check, made before a round's first write); it writes
    // nothing. Later rounds reuse that answer while the schema is unchanged.
    assert_eq!(round_writes.load(Ordering::SeqCst), 0);
    round_selects.store(0, Ordering::SeqCst);
    retire.check().await;
    assert_eq!(listed.reads(), 2, "1 agent.retired_chats call per round");
    assert_eq!(
        (
            round_selects.load(Ordering::SeqCst),
            round_writes.load(Ordering::SeqCst)
        ),
        // the schema version the store-known answer is reused under,
        // deleting, pending discards, the streams of erased chats, the
        // recorded unknown list member, retire_refs, left_stored; 0 writes
        (7, 0),
        "1 round with nobody retired executes 5 SELECTs (deleting, pending_discards, erased_streams, retire_refs, left_stored) and 0 writes"
    );

    // 3. Start: `Retire::run` bumps once, and the marker watch's first report
    // (the marker as it stands) is folded into the start round when it comes
    // before that round has read the list.
    let listed_start = Arc::new(Listed::default());
    let retire_start = Retire::new(Arc::clone(&listed_start), Arc::clone(&host));
    retire_start.bump(); // What `Retire::run` does at entry.
    let watch_state = crate::entorhinal_changes::WatchState::for_marker("retire");
    crate::entorhinal_changes::observe(
        &watch_state,
        crate::retire::AGENTS_MARKER,
        WatchEvent::Snapshot {
            entries: vec![RegisterEntry {
                key: crate::retire::AGENTS_MARKER.into(),
                value: br#"{"generation":1,"incarnation":"abc"}"#.to_vec(),
                revision: BusRevision(1),
            }],
            revision: BusRevision(1),
        },
        &|| retire_start.marker_changed(),
    );
    retire_start.step().await;
    retire_start.step().await;
    assert_eq!(
        listed_start.reads(),
        1,
        "startup with an existing 'agents' marker runs 1 round (1 RPC)"
    );

    // 4. Per nightly run: `mark_run` (1 SELECT with 2 subqueries) + `chat_closed_since` (1 SELECT).
    {
        round_selects.store(0, Ordering::SeqCst);
        let conn = host.conn.lock().unwrap();
        crate::retire::fence::mark_run(&conn, 4242).unwrap();
        assert_eq!(
            crate::retire::fence::chat_closed_since(&conn, 4242).unwrap(),
            None
        );
    }
    assert_eq!(
        round_selects.load(Ordering::SeqCst),
        6, // outer SELECT + 2 subqueries in mark_run, and outer SELECT + 2 subqueries in chat_closed_since
        "nightly mark_run + chat_closed_since SQL select authorizations"
    );

    // 5. Per session Setup: synchronous Gate::check is 0 SQL, and first Setup per
    // loaded session queues 1 background `session_agent` insert; second Setup queues 0.
    let module = Module::new(
        IdleRunner,
        Settings::default(),
        Some(ContextDb::open(&ctx_path).unwrap()),
        Some(Store::open(&ses_path).unwrap()),
    );
    assert_eq!(module.hold_closed_chats().unwrap(), 0);
    let before_queued = super::setups_queued();
    let route = Route {
        session: SessionRef::new(RUNNER, HARNESS, "ses_cost_probe"),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: Some(LIVE_AGENT.into()),
    };
    let setup_req = SetupRequest::new(
        "worker",
        ModelRef::new("anthropic", "claude-opus-5-5"),
        200_000,
        16_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    );
    let session = route.session.clone();
    module.setup(route.clone(), setup_req.clone()).unwrap();
    module.setup(route, setup_req).unwrap();
    module.idle_foreground(&session).await.unwrap();
    assert_eq!(super::setups_queued() - before_queued, 1);

    // 6. Per indexed message when `RETIRE_SEEN == false` vs `true`.
    {
        crate::retire::fence::retire_seen(false);
        round_selects.store(0, Ordering::SeqCst);
        round_writes.store(0, Ordering::SeqCst);
        let conn = host.conn.lock().unwrap();
        assert!(!crate::retire::fence::message_text_fenced(&conn, "ses_live").unwrap());
        assert_eq!(
            (
                round_selects.load(Ordering::SeqCst),
                round_writes.load(Ordering::SeqCst)
            ),
            (0, 0),
            "0 SQL statements in message_text_fenced when RETIRE_SEEN is false"
        );
        crate::context_migrations::retire_114::create_fence(&conn).unwrap();
        round_selects.store(0, Ordering::SeqCst);
        round_writes.store(0, Ordering::SeqCst);
        assert!(!crate::retire::fence::message_text_fenced(&conn, "ses_live").unwrap());
        assert_eq!(
            (
                round_selects.load(Ordering::SeqCst),
                round_writes.load(Ordering::SeqCst)
            ),
            (2, 1), // SELECT EXISTS (... sqlite_schema ...) + UPDATE retire_chats
            "message_text_fenced executes SELECT EXISTS + UPDATE retire_chats per message while fence stands"
        );
    }
}

/// Q6 & Q7 Control: Full-store schema comparison of fresh 114 vs upgraded-from-113
/// store; rollback refusal while `deleting`, `deleted`, or `parked` (Claim 7.1);
/// `rollback_context_114` not checking `ServingLock` (caveat on Claim 7.1);
/// `Gate::claim_for_move` vs `try_hold_deciding` + `refuse_offline` (Claim 7.2);
/// and cross-harness shared chat id when `opened_here: true` populates
/// `also_held_by` (Claim 7.3).
#[tokio::test]
async fn review5_control_q6_q7_migration_114_full_shape_rollback_and_three_earlier_claims() {
    let dir = tempfile::tempdir().unwrap();
    let fresh_path = dir.path().join("fresh.db");
    let upg_path = dir.path().join("upgraded.db");

    drop(ContextDb::create(&fresh_path).unwrap());
    // Build a 113 store and upgrade it via `ContextDb::open`.
    drop(crate::context_migrations::tests_114::store_at_113(
        &upg_path,
    ));
    assert_eq!(
        live_schema_version(&Connection::open(&upg_path).unwrap()).unwrap(),
        113
    );
    drop(ContextDb::open(&upg_path).unwrap());

    let full_shape = |path: &std::path::Path| -> Vec<String> {
        let conn = Connection::open(path).unwrap();
        let mut out: Vec<String> = conn
            .prepare(
                "SELECT type || '|' || name || '|' || tbl_name || '|' || COALESCE(sql, '')
                   FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY 1",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for t in tables {
            let cols: Vec<String> = conn
                .prepare("SELECT cid || ':' || name || ':' || type || ':' || \"notnull\" || ':' || COALESCE(dflt_value, '') || ':' || pk || ':' || hidden FROM pragma_table_xinfo(?1) ORDER BY cid")
                .unwrap()
                .query_map([&t], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            out.push(format!("cols|{t}|{}", cols.join(",")));
        }
        out
    };
    assert_eq!(
        full_shape(&fresh_path),
        full_shape(&upg_path),
        "fresh store and store upgraded from 113 differ in schema shape"
    );

    for path in [&fresh_path, &upg_path] {
        crate::context_migrations::tests_114::discard_empty_import_tables(path);
    }

    // Claim 7.1: Rollback refuses `deleting` unconditionally (even with `give_up_deleted = true`),
    // and refuses `deleted` and `parked` unless `give_up_deleted = true`.
    {
        let conn = Connection::open(&upg_path).unwrap();
        crate::context_migrations::tests_114::add_later_tables(&conn);
        assert!(rows::begin_delete(&conn, GONE, RETIRED, 1).unwrap());
    }
    assert!(crate::context_db::check_rollback_context_114_with(&upg_path, true).is_err());
    assert!(crate::context_db::rollback_context_114_with(&upg_path, true).is_err());
    {
        let mut conn = Connection::open(&upg_path).unwrap();
        rows::park(&mut conn, GONE, 2).unwrap();
    }
    assert!(crate::context_db::check_rollback_context_114(&upg_path).is_err());
    assert!(crate::context_db::rollback_context_114(&upg_path).is_err());
    assert!(crate::context_db::check_rollback_context_114_with(&upg_path, true).is_ok());

    // Caveat on Claim 7.1: `rollback_context_114` does not check `ServingLock`,
    // succeeding while a `ServingLock` is held in-process on `fresh_path`.
    {
        let _held_lock = crate::serving_lock::acquire(&fresh_path, Duration::ZERO)
            .await
            .unwrap();
        // Since this check, the rollback takes the serving lock: it refuses
        // while a ck-mc serves the store.
        let rolled_while_locked = crate::context_db::rollback_context_114(&fresh_path);
        assert!(
            rolled_while_locked
                .as_ref()
                .is_err_and(|error| error.starts_with("serving_lock_held")),
            "{rolled_while_locked:?}"
        );
    }

    // Claim 7.2: `Gate::claim_for_move` and `try_hold_deciding` mutually exclude,
    // and `refuse_offline` refuses `'parked'` as well as `'deleting'`/`'deleted'`.
    let gate = crate::agent_data::gate::Gate::default();
    let claim = gate.claim_for_move("ses_mutual").unwrap();
    assert!(!gate.try_hold_deciding("ses_mutual"));
    drop(claim);
    assert!(gate.try_hold_deciding("ses_mutual"));
    assert!(gate.claim_for_move("ses_mutual").is_err());
    assert!(crate::agent_data::refuse_offline(&upg_path, [(HARNESS, GONE)]).is_err());

    // Claim 7.3: Cross-harness shared chat id when BOTH bindings have `opened_here: true`
    // populates `also_held_by` and leaves `recalls`, `session_notes`, and live rows untouched.
    {
        let d3 = tempfile::tempdir().unwrap();
        let c3 = store(d3.path());
        add_legacy_tables(&c3);
        assert!(seed_session(&c3, GONE, "opencode", 1).is_empty());
        assert!(seed_session(&c3, GONE, "pi", 2).is_empty());
        c3.execute(
            "INSERT INTO recalls VALUES (1, ?1, 'kept recall', 1)",
            [GONE],
        )
        .unwrap();
        let before = dump_without_retire(&c3);
        let h3 = Arc::new(TestHost::new(c3, d3.path()));
        let r3 = Retire::new(
            Listed::with([complete(
                vec![held_by(
                    opened(RETIRED, RETIRED, "opencode", GONE),
                    LIVE_AGENT,
                    "pi",
                )],
                true,
            )]),
            Arc::clone(&h3),
        );
        r3.check().await;
        r3.check().await;
        assert_eq!(dump_without_retire(&h3.conn.lock().unwrap()), before);
    }
}
