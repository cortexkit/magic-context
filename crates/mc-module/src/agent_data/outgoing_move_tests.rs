use super::*;
use crate::agent_data::outgoing;
use cortexkit_role_agent_data::errors::{driver_action_for, may_refuse, DriverAction, RefusalCode};
use cortexkit_role_agent_data::Op;

fn seed_move_source(machine: &Machine) {
    machine
        .conn()
        .execute_batch(
            "INSERT INTO notes(session_id,harness,content,created_at,updated_at)
         VALUES ('local-move','opencode2','note from the local move',1,1);",
        )
        .unwrap();
}

fn held(machine: &Machine) -> Option<String> {
    outgoing::owner(&machine.conn(), HARNESS, LOCAL).unwrap()
}

fn assert_prepare_waits(error: &ErrorBody) {
    let wire = serde_json::to_vec(error).unwrap();
    let error: ErrorBody = serde_json::from_slice(&wire).unwrap();
    assert_eq!(error.code, RefusalCode::Busy);
    assert!(may_refuse(Op::Prepare, &error.code));
    assert_eq!(
        driver_action_for(Op::Prepare, &error.code),
        DriverAction::RetryLater
    );
    assert_eq!(error.detail.unwrap()["refs"][0]["reason_code"], "chat_held");
}

async fn stop_after_ready(machine: &Machine) {
    let db = machine.db.clone();
    let failure = tokio::task::spawn_blocking(move || {
        move_in::tests::exit_after_phase("stage/ready");
        run(&db, &request(false))
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(failure.starts_with(move_in::MOVE_INCOMPLETE), "{failure}");
}

async fn continuation_with_old_journal(archived: bool) {
    let (_, machine) = machines(&[LOCAL]);
    seed_move_source(&machine);
    stop_after_ready(&machine).await;
    // Older builds could freeze while the mover's fences were up. Use
    // that journal image directly; a current prepare no longer makes it.
    machine
        .module
        .journal()
        .change(|contents| {
            let entry = contents.session_mut(RUNNER, HARNESS, LOCAL);
            if archived {
                entry.released = Some(journal_file::Released {
                    cut: ARCHIVED.into(),
                    holder: String::new(),
                    holder_box: None,
                    archive: Some(
                        cortexkit_role_agent_data::release::ArchiveId::new(restore::ARCHIVE_ID)
                            .unwrap(),
                    ),
                });
            } else {
                entry.moving = Some(journal_file::Moving {
                    cut: CUT.into(),
                    state: MovingState::Frozen,
                });
            }
        })
        .unwrap();
    let before = image(&machine, None);
    let failure = run(&machine.db, &request(false)).unwrap_err();
    assert!(failure.starts_with(move_in::MOVE_INCOMPLETE), "{failure}");
    assert!(
        failure.contains(if archived {
            "session_moved:"
        } else {
            "session_moving:"
        }),
        "{failure}"
    );
    assert_eq!(image(&machine, None), before);
}

#[tokio::test]
async fn audit_shared_continuation_while_journal_holds_for_export() {
    continuation_with_old_journal(false).await;
}

#[tokio::test]
async fn continuation_still_refuses_an_archived_chat() {
    continuation_with_old_journal(true).await;
}

async fn prepare_export(machine: &Machine) {
    let prepared = machine.op("prepare", CUT, &[LOCAL]).await.unwrap();
    machine.seal(CUT, &prepared);
    machine.op("export", CUT, &[LOCAL]).await.unwrap();
}

#[derive(Clone, Copy)]
enum SourceEnd {
    Frozen,
    Released,
    Archived,
}

async fn hold_to(machine: &Machine, end: SourceEnd) {
    match end {
        SourceEnd::Frozen => {
            machine.op("prepare", CUT, &[LOCAL]).await.unwrap();
        }
        SourceEnd::Released => {
            prepare_export(machine).await;
            machine.release(CUT, &[LOCAL], "machine-b").await;
        }
        SourceEnd::Archived => {
            machine.archive(CUT, &[LOCAL]).await;
        }
    }
}

async fn earlier_admission_loses_to_outgoing_cut(end: SourceEnd) {
    let (_, machine) = machines(&[LOCAL]);
    seed_move_source(&machine);
    let fixture = machine.into_image().await;
    let serial = fixture.machine();
    let racing = fixture.machine();
    hold_to(&serial, end).await;
    let expected = image(&serial, None);
    let (mut pause, stop) = boundary();
    let path = racing.db.clone();
    let mut mover = tokio::task::spawn_blocking(move || {
        move_in::AFTER_ENTRY_JOURNAL.with_borrow_mut(|hook| *hook = Some(Box::new(stop)));
        run(&path, &request(false))
    });
    at_move_boundary(&mut pause.reached, &mut mover).await;
    hold_to(&racing, end).await;
    pause.release.send(()).unwrap();
    let refused = mover.await.unwrap().unwrap_err();
    assert!(
        refused.starts_with("chat_held:") && refused.contains(CUT),
        "{refused}"
    );
    assert_eq!(held(&racing).as_deref(), Some(CUT));
    assert_eq!(
        image(&racing, None),
        expected,
        "the refused mover left state or scratch"
    );
}

#[tokio::test]
async fn an_outgoing_prepare_wins_against_a_mover_past_its_journal_read() {
    earlier_admission_loses_to_outgoing_cut(SourceEnd::Frozen).await;
}

#[tokio::test]
async fn outgoing_tombstones_still_refuse_a_mover_past_its_journal_read() {
    for end in [SourceEnd::Released, SourceEnd::Archived] {
        earlier_admission_loses_to_outgoing_cut(end).await;
    }
}

#[tokio::test]
async fn prepare_after_moving_fences_refuses_without_writing_then_exports_the_moved_rows() {
    let (_, machine) = machines(&[LOCAL]);
    seed_move_source(&machine);
    stop_after_ready(&machine).await;
    let before = image(&machine, None);
    assert_prepare_waits(&machine.op("prepare", CUT, &[LOCAL]).await.unwrap_err());
    assert_eq!(image(&machine, None), before);
    run(&machine.db, &request(false)).unwrap();
    let fingerprint = machine.fingerprint(LOCAL);
    assert!(fingerprint.rows > 0);
    let prepare = machine.op("prepare", CUT, &[LOCAL]).await.unwrap();
    let stream = prepare["items"][0]["sessionRef"].as_str().unwrap();
    let bytes = std::fs::read(source::snapshot_file(&machine.db, CUT, stream)).unwrap();
    let snapshot = snapshot::decode(&bytes).unwrap();
    let notes = moved::MOVED
        .iter()
        .position(|table| table.name == "notes")
        .unwrap();
    assert_eq!(
        snapshot.rows.tables[notes][0]["content"],
        "note from the local move"
    );
}

#[tokio::test]
async fn prepare_waits_for_the_ready_writer_before_deciding_its_hold() {
    let (_, machine) = machines(&[LOCAL]);
    seed_move_source(&machine);
    let copies = machine.into_image().await;
    let serial = copies.machine();
    run(&serial.db, &request(false)).unwrap();
    let serial_reply = serial.op("prepare", CUT, &[LOCAL]).await.unwrap();

    let racing = copies.machine();
    let (mut before_commit, stop_before) = boundary();
    let (mut after_commit, stop_after) = boundary();
    let (busy, stop_busy) = boundary();
    let path = racing.db.clone();
    let mut mover = tokio::task::spawn_blocking(move || {
        move_in::AFTER_READY_HOLD_READS.with_borrow_mut(|hook| *hook = Some(Box::new(stop_before)));
        move_in::tests::at_next_commit("stage/ready", stop_after);
        run(&path, &request(false))
    });
    at_move_boundary(&mut before_commit.reached, &mut mover).await;
    let prepare = source::OUTGOING_BUSY.scope(
        Mutex::new(Some(Box::new(stop_busy))),
        racing.op("prepare", CUT, &[LOCAL]),
    );
    tokio::pin!(prepare);
    tokio::select! {
        signal = busy.reached => signal.unwrap(),
        result = &mut prepare => panic!("prepare answered before seeking the writer: {result:?}"),
    }
    before_commit.release.send(()).unwrap();
    at_move_boundary(&mut after_commit.reached, &mut mover).await;
    let before = image(&racing, None);
    busy.release.send(()).unwrap();
    let result = prepare.await;
    let after = image(&racing, None);
    after_commit.release.send(()).unwrap();
    mover.await.unwrap().unwrap();
    assert_prepare_waits(&result.unwrap_err());
    assert_eq!(after, before);
    assert_eq!(
        racing.op("prepare", CUT, &[LOCAL]).await.unwrap(),
        serial_reply
    );
    assert_eq!(image(&racing, None), image(&serial, None));
}

#[tokio::test]
async fn a_crash_before_the_freeze_repairs_the_owner_after_refusing_a_mover() {
    let (_, machine) = machines(&[LOCAL]);
    seed_move_source(&machine);
    let copies = machine.into_image().await;
    let serial = copies.machine();
    run(&serial.db, &request(false)).unwrap();
    let machine = copies.machine();
    let phase = Plan::at("prepare outgoing hold recorded", 0, Mode::Crash);
    assert!(stopped_at(&phase, machine.op("prepare", CUT, &[LOCAL]))
        .await
        .is_none());
    assert_eq!(machine.moving(LOCAL), None);
    assert_eq!(held(&machine).as_deref(), Some(CUT));
    let before = image(&machine, None);
    let refused = run(&machine.db, &request(false)).unwrap_err();
    assert!(refused.starts_with("chat_held:"), "{refused}");
    assert!(
        refused.contains("after the module next starts if only the record remains"),
        "{refused}"
    );
    assert_eq!(image(&machine, None), before);
    let machine = machine.restart().await;
    assert_eq!(held(&machine), None);
    run(&machine.db, &request(false)).unwrap();
    assert_eq!(image(&machine, None), image(&serial, None));
}

#[tokio::test]
async fn service_ready_refuses_a_durable_outgoing_owner_not_yet_in_the_journal() {
    let (_, machine) = machines(&[LOCAL]);
    let params = switch_list(&machine);
    let phase = Plan::at("prepare outgoing hold recorded", 0, Mode::Crash);
    assert!(stopped_at(&phase, machine.op("prepare", CUT, &[LOCAL]))
        .await
        .is_none());
    assert_eq!(machine.moving(LOCAL), None);
    let before = image(&machine, None);
    assert_eq!(
        switch_call(&machine, "move.check", &params).await.unwrap()["ok"],
        true
    );
    let refused = switch_call(&machine, "move.run", &params)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "chat_held", "{refused:?}");
    assert!(refused.message.contains(CUT), "{refused:?}");
    assert_eq!(image(&machine, None), before);
}

#[tokio::test]
async fn a_crash_after_abort_repairs_the_owner_and_an_ordinary_abort_removes_it() {
    let (_, machine) = machines(&[LOCAL]);
    machine.op("prepare", CUT, &[LOCAL]).await.unwrap();
    assert_eq!(held(&machine).as_deref(), Some(CUT));
    let frozen = machine.into_image().await;
    let serial = frozen.machine();
    serial.op("abort", CUT, &[LOCAL]).await.unwrap();
    assert_eq!(serial.moving(LOCAL), None);
    assert_eq!(held(&serial), None);

    let interrupted = frozen.machine();
    let phase = Plan::at("agent_data.abort recorded", 0, Mode::Crash);
    assert!(stopped_at(&phase, interrupted.op("abort", CUT, &[LOCAL]))
        .await
        .is_none());
    assert_eq!(interrupted.moving(LOCAL), None);
    assert_eq!(held(&interrupted).as_deref(), Some(CUT));
    let recovered = interrupted.restart().await;
    assert_eq!(held(&recovered), None);
    assert_eq!(image(&recovered, None), image(&serial, None));
}

#[tokio::test]
async fn startup_rebuilds_outgoing_holds_from_old_freezes_and_both_tombstones() {
    for end in [SourceEnd::Frozen, SourceEnd::Released, SourceEnd::Archived] {
        let (_, machine) = machines(&[LOCAL]);
        hold_to(&machine, end).await;
        let expected = image(&machine, None);
        // The previous build wrote this journal, but had no SQLite row.
        assert_eq!(
            machine
                .conn()
                .execute(
                    "DELETE FROM schema_migrations_meta WHERE key=?1",
                    [outgoing::key(HARNESS, LOCAL)]
                )
                .unwrap(),
            1
        );
        let journal = machine.journal_bytes();
        let machine = machine.restart().await;
        assert_eq!(held(&machine).as_deref(), Some(CUT));
        assert_eq!(machine.journal_bytes(), journal);
        assert_eq!(image(&machine, None), expected);
        let refused = run(&machine.db, &request(false)).unwrap_err();
        assert!(
            refused.starts_with("session_moving:") || refused.starts_with("session_moved:"),
            "{refused}"
        );
    }
}

#[tokio::test]
async fn return_clears_the_tombstone_and_releases_the_name_for_moving() {
    let (_, machine) = machines(&[LOCAL]);
    seed_move_source(&machine);
    machine.archive(ARCHIVED, &[LOCAL]).await;
    assert_eq!(held(&machine).as_deref(), Some(ARCHIVED));
    restore_file(&machine.shared, ARCHIVED, RESTORE, LOCAL);
    machine
        .restore("import", RESTORE, Some(ARCHIVED), &[LOCAL])
        .await
        .unwrap();
    machine
        .restore("activate", RESTORE, Some(ARCHIVED), &[LOCAL])
        .await
        .unwrap();
    assert_eq!(held(&machine), None);
    assert!(machine.entry(LOCAL).unwrap().released.is_none());
    run(&machine.db, &request(false)).unwrap();
}

#[tokio::test]
async fn retire_erases_released_hold_and_startup_does_not_recreate_it() {
    let (_, machine) = machines(&[LOCAL]);
    machine.archive(CUT, &[LOCAL]).await;
    let mut conn = machine.conn();
    let agent = "retired";
    assert!(crate::retire::rows::begin_delete(&conn, LOCAL, agent, 1).unwrap());
    crate::retire::delete::delete_session(
        &mut conn,
        crate::retire::delete::Target {
            session: LOCAL,
            agent,
        },
    )
    .unwrap();
    assert_eq!(held(&machine), None);
    drop(conn);
    let machine = machine.restart().await;
    assert_eq!(held(&machine), None);
}

#[tokio::test]
async fn legacy_resume_holds_the_exact_source_and_checks_foreign_owners_before_replay() {
    let (_, machine) = machines(&[LOCAL]);
    seed_move_source(&machine);
    machine
        .conn()
        .execute_batch(
            "UPDATE replica_state SET store_id='12345678901234567890123456789012' WHERE id=1;
         UPDATE schema_migrations SET applied_at=0;",
        )
        .unwrap();
    stop_after_ready(&machine).await;
    let req = request(false);
    let progress = progress(&req);
    let mut conn = machine.conn();
    let mut record = crate::move_batches::record(&conn, &progress)
        .unwrap()
        .unwrap();
    assert_eq!(record["state"], "applying");
    assert_eq!(record["next"], 0);
    // The base's unguarded stage saves an applying cursor and its
    // retire_guard member, but does not publish provisional fences.
    record[crate::move_batches::GUARD] = json!(["local-move", LOCAL]);
    conn.execute(
        "UPDATE schema_migrations_meta SET value=?2 WHERE key=?1",
        params![progress, record.to_string()],
    )
    .unwrap();
    for (harness, session) in [("opencode2", "local-move"), (HARNESS, LOCAL)] {
        assert_eq!(
            conn.execute(
                "DELETE FROM schema_migrations_meta WHERE key=?1",
                [move_in::fence_key(harness, session)]
            )
            .unwrap(),
            1
        );
    }
    assert_eq!(
        crate::retire::rows::unfinished_plans(&conn, "local-move").unwrap(),
        [progress]
    );
    let before = image(&machine, None);
    let at = SessionRef::new("other-runner", "opencode2", "local-move");
    let result = crate::agent_data::install::claim(&mut conn, CUT, &[at]).unwrap();
    assert!(matches!(
        result,
        Some(crate::agent_data::install::ClaimRefusal::Mover(0))
    ));
    assert_eq!(image(&machine, None), before);

    let install = crate::agent_data::install::key(CUT, HARNESS, LOCAL);
    crate::retire::rows::name_plan(&conn, &[LOCAL.to_owned()], &install).unwrap();
    let before = image(&machine, None);
    let held = run(&machine.db, &req).unwrap_err();
    assert!(
        held.starts_with(move_in::MOVE_INCOMPLETE) && held.contains("chat_held:"),
        "{held}"
    );
    assert_eq!(image(&machine, None), before);
    crate::retire::rows::unname_plan(&conn, &[LOCAL.to_owned()], &install).unwrap();

    let reply = run(&machine.db, &req).unwrap();
    let (context, sessions, _) = image(&machine, None);
    let pins = format!(
        "{}  context rows\n{}  sessions rows\n{}  reply\n",
        sha256(&serde_json::to_vec(&context).unwrap()),
        sha256(&serde_json::to_vec(&sessions).unwrap()),
        sha256(&serde_json::to_vec(&reply).unwrap())
    );
    if let Some(path) = std::env::var_os("MC_LEGACY_RUNNER_PIN_OUT") {
        std::fs::write(path, &pins).unwrap();
    } else {
        assert_eq!(
            pins,
            include_str!("../../testdata/harness-change-move-125/legacy-resume.sha256")
        );
    }
}

#[tokio::test]
async fn missing_install_completion_row_is_a_permanent_participant_failure() {
    let (sender, destination) = machines(&[LOCAL]);
    Receiver::Install.staged(&sender, &destination).await;
    let paused = Plan::at("activate state cleared", 0, Mode::Pause);
    let (activated, ()) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&paused),
            Receiver::Install.activate(&destination)
        ),
        async {
            paused.reached().await;
            let key = crate::agent_data::install::key(CUT, HARNESS, LOCAL);
            assert_eq!(
                destination
                    .conn()
                    .execute("DELETE FROM schema_migrations_meta WHERE key=?1", [key])
                    .unwrap(),
                1
            );
            paused.go_on();
        }
    );
    let error = activated.unwrap_err();
    assert_eq!(error.code, RefusalCode::ParticipantFailed);
    assert_eq!(
        driver_action_for(Op::Activate, &error.code),
        DriverAction::TerminalForStep
    );
    assert!(
        error.message.contains("progress record is missing"),
        "{error:?}"
    );
}
