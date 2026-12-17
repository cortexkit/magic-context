//! The doctor's finding for chats of a retired agent left stored names the
//! tables a store holds that this build does not know.

use rusqlite::Connection;

#[test]
fn doctor_names_both_sides_of_a_stalled_local_move_once() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let fixture = |from: &str, to: &str, state: &str, started: Option<u64>| {
        let mut marker = serde_json::json!({"version":3,"state":state,"source_runner_entries":true,
            "source_harness":"pi","source_session":from,"harness":"opencode2","session":to});
        conn.execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            rusqlite::params![
                crate::move_in::fence_key("opencode2", to),
                marker.to_string()
            ],
        )
        .unwrap();
        if let Some(started) = started {
            marker["prepared"] = serde_json::json!({"moved_at":started});
        }
        conn.execute(
            "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
            rusqlite::params![crate::move_in::fence_key("pi", from), marker.to_string()],
        )
        .unwrap();
    };
    fixture("older", "older-destination", "moving", Some(10));
    fixture("just-ten", "fresh-destination", "moving", Some(100_000));
    fixture("finished", "finished-destination", "moved", Some(10));
    fixture("no-time", "legacy-destination", "moving", None);
    let mut findings = Vec::new();
    super::stale_local_moves(&conn, 700_000, &mut findings).unwrap();
    assert_eq!(findings.len(), 1);
    let text = format!("{findings:?}");
    for wanted in [
        "moves.unfinished_local",
        "pi/older",
        "opencode2/older-destination",
        "Send the same move request again",
    ] {
        assert!(text.contains(wanted), "{text}");
    }
    for unwelcome in ["just-ten", "finished-destination", "legacy-destination"] {
        assert!(!text.contains(unwelcome), "{text}");
    }
}

fn store(dir: &std::path::Path) -> Connection {
    crate::retire::tests::fixture_tests::store(dir)
}

#[test]
fn doctor_names_indexed_preparations_after_an_interrupted_discard() {
    use crate::{
        move_batches::{discard_staging, record, Plan},
        move_in::tests::exit_after_phase,
    };
    let chat = "staging-chat";
    for boundary in ["stage/discard/takeover", "stage/discard"] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        let plan_key = crate::move_in::runner_progress_key("pi", chat);
        let plan = || {
            let plan = Plan::default();
            plan.guard(&[chat]);
            plan.execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES (?1,'pi','prepared note',1,1)", rusqlite::params![chat]).unwrap();
            plan
        };
        exit_after_phase("stage/batch");
        assert_eq!(
            plan()
                .stage(&mut conn, &plan_key, serde_json::json!({}))
                .unwrap_err(),
            "simulated process exit after commit"
        );
        exit_after_phase(boundary);
        assert_eq!(
            discard_staging(&mut conn, &plan_key, None).unwrap_err(),
            "simulated process exit after commit"
        );
        let staged = record(&conn, &plan_key).unwrap().unwrap();
        assert_eq!(staged["state"], "staging");
        use crate::retire::{
            deciding::{mark, ToMark, MOVE_UNFINISHED},
            Done,
        };
        let decided = mark(
            &mut conn,
            vec![ToMark {
                session: chat.to_owned(),
                agent: "retired-agent".into(),
                named: ["retired-agent".to_owned()].into_iter().collect(),
                holders: vec![],
            }],
            &[],
            None,
            1,
        )
        .unwrap();
        assert_eq!(
            decided,
            [(chat.to_owned(), Done::LeftStored(MOVE_UNFINISHED))]
        );
        let mut findings = Vec::new();
        assert!(super::retire_left_stored(&conn, &[], &mut findings)
            .unwrap()
            .is_empty());
        let text = format!("{findings:?}");
        assert!(
            text.contains("unfinished_plan_1_code") && text.contains(&super::table_code(&plan_key)),
            "{text}"
        );

        plan()
            .stage(&mut conn, &plan_key, serde_json::json!({}))
            .unwrap();
        assert!(crate::retire::rows::unfinished_plans(&conn, chat)
            .unwrap()
            .is_empty());
        let done = record(&conn, &plan_key).unwrap().unwrap();
        assert_eq!(done["state"], "done");
        assert!(done.get("stage_token").is_none());
    }
}

#[test]
fn doctor_counts_search_rows_with_no_owner_without_naming_any_chat() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "INSERT INTO message_history_fts(session_id,message_id) VALUES
        (NULL,'one'), (NULL,'two'), (17,'number'), ('private-chat','named');",
    )
    .unwrap();
    let mut findings = Vec::new();
    super::search_rows_without_owner(&conn, &mut findings).unwrap();
    assert_eq!(
        findings,
        [super::finding(
            "retire.search_rows_without_owner",
            super::Severity::Info,
            "Some search rows name no chat and cannot be attributed to one; they stay stored.",
            vec![super::count("rows", 2)],
        )]
    );
}

#[test]
fn wrong_owner_and_old_move_records_are_left_and_counted_without_naming_chat_ids() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let id = "private-retired-id";
    let wrong = crate::move_in::fence_key("pi", id);
    let old = crate::move_in::fence_key("opencode", id);
    let wrong_legacy = crate::move_in::fence_key("opencode2", id);
    let cases = [
        (
            &wrong,
            r#"{"version":3,"state":"moved","harness":"pi","session":"private-other-id"}"#,
        ),
        (&old, r#"{"version":2,"state":"moved"}"#),
        (
            &wrong_legacy,
            r#"{"version":2,"state":"relocating","harness":"opencode2","session":"private-other-id","old_summary_part_data":"legacy text"}"#,
        ),
    ];
    for (key, value) in cases {
        conn.execute(
            "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
            rusqlite::params![key, value],
        )
        .unwrap();
    }
    let removed = crate::retire::delete::delete_session(
        &mut conn,
        crate::retire::tests::fixture_tests::everything("pi", id),
    )
    .unwrap();
    assert_eq!(removed.rows, 0);
    for (key, value) in cases {
        let kept: String = conn
            .query_row(
                "SELECT value FROM schema_migrations_meta WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, value);
    }
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    assert_eq!(findings.len(), 1);
    let text = format!("{:?}", findings[0]);
    assert!(text.contains("retire.unowned_move_records"), "{text}");
    assert!(
        text.contains(crate::move_in::FENCE_PREFIX.trim_end_matches(':')),
        "{text}"
    );
    assert!(
        text.contains("legacy_fences_may_hold_summary_text"),
        "{text}"
    );
    assert!(!text.contains("private-"), "{text}");
    assert_eq!(
        crate::retire::move_records::MoveRecords::read(&conn)
            .unwrap()
            .unowned()
            .collect::<Vec<_>>(),
        [(crate::move_in::FENCE_PREFIX, 3)]
    );
}

#[test]
fn unknown_metadata_is_left_and_reported_without_holding_the_chat() {
    use crate::retire::deciding::{mark, ToMark};

    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    let id = "private-retired-id";
    let unknown = format!("future_family:{id}");
    crate::retire::metadata::test_guard::insert_unclassified_fixture(
        &conn,
        &unknown,
        "unknown data",
        "exercise a family this build does not know",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO schema_migrations_meta VALUES (?1,'ignored data')",
        [format!("retrospective_activity:{id}")],
    )
    .unwrap();
    let decided = mark(
        &mut conn,
        vec![ToMark {
            session: id.into(),
            agent: "agent-one".into(),
            named: Default::default(),
            holders: vec![],
        }],
        &[],
        None,
        1,
    )
    .unwrap();
    assert_eq!(decided, [(id.to_owned(), crate::retire::Done::Deleted)]);
    crate::retire::delete::delete_session(
        &mut conn,
        crate::retire::tests::fixture_tests::everything("pi", id),
    )
    .unwrap();
    let val: String = conn
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key=?1",
            [&unknown],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(val, "unknown data");
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    let text = format!("{findings:?}");
    assert!(text.contains("retire.unknown_metadata_families"), "{text}");
    assert!(text.contains("future_family"), "{text}");
    assert!(!text.contains(id), "{text}");
}

#[test]
fn doctor_recognizes_pi_settled_at_rows_and_leaves_them_stored() {
    use crate::retire::tests::fixture_tests::{pi_settled_at_rows, seed_pi_settled_at};

    let dir = tempfile::tempdir().unwrap();
    let fixture = store(dir.path());
    let path = fixture.path().unwrap().to_owned();
    drop(fixture);
    let conn = Connection::open(path).unwrap();
    let expected = seed_pi_settled_at(&conn, "private-pi-chat");
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    assert!(findings.is_empty(), "{findings:?}");
    assert_eq!(pi_settled_at_rows(&conn), expected);
}

#[test]
fn the_left_stored_finding_names_the_unknown_tables_of_both_stores() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "CREATE TABLE summary_quotes (compartment_id INTEGER, quote TEXT);
         INSERT INTO retire_chats (session, agent_id, state, reason, state_at)
             VALUES ('ses_a', 'agent-a', 'left_stored', 'store_not_known', 1),
                    ('ses_b', 'agent-a', 'left_stored', 'held_by_another', 1);",
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &["Future_Notes".to_owned()], &mut findings).unwrap();
    // The store's unknown tables are a finding of their own, and the chats
    // left stored for them name them too.
    assert_eq!(findings.len(), 2);
    let store = format!("{:?}", findings[0]);
    assert!(store.contains("retire.store_not_known"), "{store}");
    assert!(store.contains("a retired Fonso"), "{store}");
    assert!(store.contains("context.summary_quotes"), "{store}");
    assert!(store.contains("sessions.future_notes"), "{store}");
    let text = format!("{:?}", findings[1]);
    assert!(text.contains("a retired Fonso"), "{text}");
    assert!(text.contains("context.summary_quotes"), "{text}");
    assert!(text.contains("sessions.future_notes"), "{text}");
    assert!(text.contains("unknown_table_1_code"), "{text}");
}

/// An unknown trigger is named as an unknown table is: by store, with the
/// table it is on and its name. A store with more unknown parts than a
/// finding can name still makes a finding, naming as many as fit and
/// counting them all.
#[test]
fn the_store_not_known_finding_names_an_unknown_trigger() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "CREATE TRIGGER copy_summaries AFTER DELETE ON compartments BEGIN SELECT 1; END;",
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    let store_finding = format!("{:?}", findings[0]);
    assert!(
        store_finding.contains("retire.store_not_known"),
        "{store_finding}"
    );
    assert!(
        store_finding.contains("unknown_trigger_1_code"),
        "{store_finding}"
    );
    assert!(
        store_finding.contains("context.compartments.copy_summaries"),
        "{store_finding}"
    );
    assert!(
        !store_finding.contains("unknown_table_1_code"),
        "{store_finding}"
    );

    for n in 0..14 {
        conn.execute_batch(&format!(
            "CREATE TRIGGER copy_{n} AFTER DELETE ON tags BEGIN SELECT 1; END;"
        ))
        .unwrap();
    }
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &["future_a".to_owned()], &mut findings).unwrap();
    let many = format!("{:?}", findings[0]);
    // Sixteen parts and fifteen places after the count: fourteen names,
    // shared between the kinds, so the session store's one table is named
    // beside thirteen triggers, and the last place says two are not named.
    assert!(many.contains("unknown_trigger_13_code"), "{many}");
    assert!(!many.contains("unknown_trigger_14_code"), "{many}");
    assert!(many.contains("sessions.future_a"), "{many}");
    assert!(many.contains("not_shown"), "{many}");
}

/// A store with forty unknown tables and forty unknown triggers, five
/// unknown tables of the session store, a chat left stored for each reason
/// and thirty unfinished move plans. Both findings stay within the doctor's
/// sixteen details, say how many names they leave out, name triggers and the
/// session store's tables beside the first store's tables, and the
/// left-stored finding keeps the count of unfinished plans and the first of
/// their names.
#[test]
fn r8_q6_forty_unknown_tables_and_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    for n in 0..40 {
        conn.execute_batch(&format!(
            "CREATE TABLE r8_unknown_{n} (x TEXT);
             CREATE TRIGGER r8_trigger_{n} AFTER DELETE ON tags BEGIN SELECT 1; END;"
        ))
        .unwrap();
    }
    for (n, reason) in [
        "not_caught_up",
        "held_by_another",
        "record_disagrees",
        "store_not_known",
        "list_unknown",
        "holder_not_listed",
        "move_unfinished",
    ]
    .iter()
    .enumerate()
    {
        conn.execute(
            "INSERT INTO retire_chats (session, agent_id, state, reason, state_at) VALUES (?1, 'agent-a', 'left_stored', ?2, 1)",
            rusqlite::params![format!("ses_{n}"), reason],
        )
        .unwrap();
    }
    for n in 0..30 {
        let cut = format!("cut-{n}");
        let plan = crate::agent_data::install::key(&cut, "pi", "ses_6");
        let progress =
            serde_json::json!({"cut":cut, "harness":"pi", "session":"ses_6", "state":"applying"});
        conn.execute(
            "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
            rusqlite::params![plan, progress.to_string()],
        )
        .unwrap();
        crate::retire::rows::name_plan(&conn, &["ses_6".into()], &plan).unwrap();
    }
    let sessions: Vec<String> = (0..5).map(|n| format!("future_{n}")).collect();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &sessions, &mut findings).unwrap();
    let store_not_known = findings
        .iter()
        .map(|finding| format!("{finding:?}"))
        .find(|text| text.contains("retire.store_not_known"))
        .unwrap();
    let left_stored = findings
        .iter()
        .map(|finding| format!("{finding:?}"))
        .find(|text| text.contains("retire.left_stored"))
        .unwrap();
    // 85 parts; the count, 14 names and the number not named.
    assert!(store_not_known.contains("not_shown"), "{store_not_known}");
    assert!(
        store_not_known.contains("unknown_trigger_1_code"),
        "{store_not_known}"
    );
    assert!(
        store_not_known.contains("sessions.future_0"),
        "{store_not_known}"
    );
    assert!(
        store_not_known.contains("context.r8_unknown_"),
        "{store_not_known}"
    );
    // The unfinished plans keep their count and their first names.
    assert!(left_stored.contains("unfinished_plans"), "{left_stored}");
    assert!(
        left_stored.contains("unfinished_plan_1_code"),
        "{left_stored}"
    );
    assert!(left_stored.contains("not_shown"), "{left_stored}");
    assert!(
        left_stored.contains("unknown_trigger_1_code"),
        "{left_stored}"
    );
    // The doctor's own finding type refuses more than sixteen details with
    // a panic, so reaching here shows both stayed within it.
}

#[test]
fn missing_move_record_findings_distinguish_install_claim_phases() {
    use crate::agent_data::journal::{Contents, Cut, Moving, MovingState, Prepared};
    use cortexkit_role_agent_data::step::Step;

    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let mut contents = Contents::default();
    for (cut, session, state) in [
        ("installing", "one", MovingState::Activating),
        ("staged", "two", MovingState::Staged),
    ] {
        let item = Prepared {
            ref_kind: "fixture".into(),
            reference: session.into(),
            runner: "runner".into(),
            harness: "pi".into(),
            session: session.into(),
            session_ref: session.into(),
            start: 0,
            end: 1,
            digest: "snapshot".into(),
            body: "body".into(),
        };
        contents
            .session_mut(&item.runner, &item.harness, &item.session)
            .moving = Some(Moving {
            cut: cut.into(),
            state,
        });
        contents.cuts.insert(
            cut.into(),
            Cut {
                step: Step::Imported,
                activate_request: (state == MovingState::Activating).then(|| "activate".into()),
                imported: vec![item],
                ..Default::default()
            },
        );
        let plan = crate::agent_data::install::key(cut, "pi", session);
        crate::retire::rows::name_plan(&conn, &[session.into()], &plan).unwrap();
    }
    let wrong = crate::agent_data::install::key("installing", "opencode", "one");
    crate::retire::rows::name_plan(&conn, &["one".into()], &wrong).unwrap();
    let mut findings = Vec::new();
    let names = super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    assert_eq!(names.len(), 3);
    super::report_missing_plans(&names, Some(&contents), &mut findings);
    let text = format!("{findings:?}");
    assert_eq!(findings.len(), 3, "{text}");
    for code in [
        "retire.missing_move_record",
        "retire.restore_may_be_starting",
        "retire.restore_in_progress",
    ] {
        assert!(text.contains(code), "{text}");
    }
}

/// Chats left stored for other reasons name no tables, and a store whose
/// historic leftover tables are all known names none either.
#[test]
fn the_left_stored_finding_names_no_table_without_an_unknown_table_reason() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    crate::retire::tests::fixture_tests::add_legacy_tables(&conn);
    conn.execute(
        "INSERT INTO retire_chats (session, agent_id, state, reason, state_at)
             VALUES ('ses_b', 'agent-a', 'left_stored', 'held_by_another', 1)",
        [],
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    let text = format!("{:?}", findings[0]);
    assert!(!text.contains("unknown_table_1_code"), "{text}");
    assert!(crate::retire::decide::unknown_tables(&conn)
        .unwrap()
        .is_empty());
}

/// A parked delete is reported, and so are moved chats that hold nothing
/// here, apart from the chats left stored.
#[test]
fn a_parked_delete_and_moved_chats_with_nothing_here_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    conn.execute_batch(
        "INSERT INTO retire_chats (session, agent_id, state, state_at)
             VALUES ('ses_p', 'agent-a', 'parked', 1);
         INSERT INTO retire_refs (ref_kind, ref, found, seen_at)
             VALUES ('pi-session', 'r1', 'nothing_stored_here', 1),
                    ('pi-session', 'r2', 'journal_unreadable', 1);",
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    let text = format!("{findings:?}");
    assert!(text.contains("retire.parked"), "{text}");
    assert!(text.contains("retire.moved_chats_not_here"), "{text}");
    assert!(text.contains("a retired Fonso"), "{text}");
    assert!(text.contains("nothing_stored_here"), "{text}");
    assert!(!text.contains("retire.left_stored"), "{text}");
}

/// The module's last recorded observation of a list member this build does
/// not know is reported with the member's place and when it was first seen;
/// with nothing recorded there is no such finding.
#[test]
fn an_unknown_list_member_the_module_recorded_is_reported_with_its_place_and_time() {
    let dir = tempfile::tempdir().unwrap();
    let conn = store(dir.path());
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    assert!(!format!("{findings:?}").contains("retire.list_member_unknown"));
    crate::retire::rows::note_unknown_member(
        &conn,
        "result.chats[3].New_Member",
        1_700_000_000_000,
    )
    .unwrap();
    let mut findings = Vec::new();
    super::retire_left_stored(&conn, &[], &mut findings).unwrap();
    assert_eq!(findings.len(), 1);
    let text = format!("{:?}", findings[0]);
    assert!(text.contains("retire.list_member_unknown"), "{text}");
    assert!(text.contains("Warning"), "{text}");
    assert!(text.contains("last recorded observation"), "{text}");
    assert!(
        text.contains("has a member this build does not know"),
        "{text}"
    );
    assert!(text.contains("retired Fonsos'"), "{text}");
    assert!(text.contains("result.chats-3-.new_member"), "{text}");
    assert!(text.contains("1700000000000"), "{text}");
}
