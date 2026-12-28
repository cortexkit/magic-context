use super::*;
use crate::retire::deciding::{mark, ToMark, MOVE_UNFINISHED};
use crate::retire::rows as retire_rows;
use crate::retire::tests::support_tests::{complete, opened, Listed, TestHost};
use crate::retire::{Done, Retire, REPEAT_AFTER};

const AGENT: &str = "retired-agent";
const DESTINATION: &str = "cc-synthetic";

// Old stages can still be present on disk. Exercise the staging machinery
// directly, without admitting this request through the public mover.
fn run_legacy_runner_stage(fixture: &Fixture, request: &MoveRequest) -> Result<Moved, String> {
    runner::move_in(
        ContextDb::open(&fixture.path("context.db"))?,
        &Store::open(&fixture.path("sessions.db"))?,
        &crate::pass::Settings::default().into(),
        request,
        None,
    )
}

#[test]
fn same_name_runner_stage_can_restart_without_changing_the_finished_rows_or_reply() {
    let seed = Fixture::new();
    seed.context().execute_batch(
        "INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES ('shared','same-1',1,'user','search text');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('shared',1,last_insert_rowid());",
    ).unwrap();
    let bytes = seed.bytes();
    let uninterrupted = Fixture::from_bytes(&bytes);
    let interrupted = Fixture::from_bytes(&bytes);
    let req: MoveRequest = serde_json::from_value(json!({
        "session":{"runner":"target-runner","harness":"opencode2","session":"shared"},
        "source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "context_window":100_000,"output_reserve":1_000,"now":10,
        "newest":{"ordinal":1,"mid":"same-1","digest":"synthetic"},
        "messages":[{"mid":"same-1","entry":1,"source_entry":1}]
    }))
    .unwrap();
    let expected = run_legacy_runner_stage(&uninterrupted, &req).unwrap();
    let key = runner::progress_key("opencode2", "shared");
    exit_after_phase("stage/batch");
    assert_eq!(
        run_legacy_runner_stage(&interrupted, &req).unwrap_err(),
        "simulated process exit after commit"
    );
    let staged = crate::move_batches::record(&interrupted.context(), &key)
        .unwrap()
        .unwrap();
    let old_token = staged["stage_token"]
        .as_str()
        .expect("a staged attempt has a token");
    let path = interrupted.path("context.db");
    let abandoned = old_token.to_owned();
    let observed = key.clone();
    crate::move_in::tests::at_next_commit("stage/start", move || {
        let conn = Connection::open(path).unwrap();
        let new = crate::move_batches::record(&conn, &observed)
            .unwrap()
            .unwrap();
        assert_ne!(new["stage_token"].as_str().unwrap(), abandoned);
    });
    let actual = run_legacy_runner_stage(&interrupted, &req).unwrap();
    assert_eq!(
        serde_json::to_vec(&actual).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );

    let conn = interrupted.context();
    let expected_epoch = retire_rows::plan_epoch(&uninterrupted.context()).unwrap();
    // Both the abandoned stage's start and its later discard changed
    // which chats were held in the retire index.
    assert_eq!(retire_rows::plan_epoch(&conn).unwrap(), expected_epoch + 2);
    assert_eq!(
        crate::move_batches::record(&conn, &key).unwrap().unwrap()["state"],
        "done"
    );
    let (low, high) = crate::move_batches::batch_bounds(&key);
    let scratch: i64 = conn.query_row("SELECT count(*) FROM schema_migrations_meta WHERE (key>=?1 AND key<?2) OR instr(value,?3)>0", params![low, high, old_token], |row| row.get(0)).unwrap();
    assert_eq!(scratch, 0);
    conn.execute(
        "UPDATE schema_migrations_meta SET value=CAST(?1 AS TEXT) WHERE key=?2",
        params![expected_epoch, retire_rows::PLAN_EPOCH_KEY],
    )
    .unwrap();
    assert_eq!(images(&interrupted), images(&uninterrupted));
}

#[test]
fn a_refused_same_name_rerun_discards_the_stage_and_its_retire_hold_together() {
    let fixture = Fixture::new();
    let valid = json!({
        "session":{"runner":"target-runner","harness":"opencode2","session":"shared"},
        "source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "context_window":100_000,"output_reserve":1_000,"now":10,
        "newest":{"ordinal":1,"mid":"same-1","digest":"synthetic"},
        "messages":[{"mid":"same-1","entry":1,"source_entry":1}]
    });
    let req = serde_json::from_value(valid.clone()).unwrap();
    let plan = runner::progress_key("opencode2", "shared");
    exit_after_phase("stage/start");
    let stop = run_legacy_runner_stage(&fixture, &req).unwrap_err();
    assert!(
        stop.ends_with("simulated process exit after commit"),
        "{stop}"
    );
    assert_eq!(
        retire_rows::unfinished_plans(&fixture.context(), "shared").unwrap(),
        std::slice::from_ref(&plan)
    );

    let path = fixture.path("context.db");
    let observed = plan.clone();
    crate::move_in::tests::at_next_commit("stage/discard", move || {
        let conn = Connection::open(path).unwrap();
        assert!(crate::move_batches::record(&conn, &observed)
            .unwrap()
            .is_none());
        assert!(retire_rows::unfinished_plans(&conn, "shared")
            .unwrap()
            .is_empty());
    });
    let mut bad = valid;
    bad["messages"] = json!([{"mid":"same-1","entry":1}]);
    let refused =
        run_legacy_runner_stage(&fixture, &serde_json::from_value(bad).unwrap()).unwrap_err();
    assert!(refused.starts_with("invalid_messages:"), "{refused}");
    let mut conn = fixture.context();
    assert!(crate::move_batches::record(&conn, &plan).unwrap().is_none());
    assert!(retire_rows::unfinished_plans(&conn, "shared")
        .unwrap()
        .is_empty());
    assert_eq!(decide(&mut conn, "shared"), Done::Deleted);
}

fn close(conn: &Connection, id: &str) {
    assert!(retire_rows::begin_delete(conn, id, AGENT, 1).unwrap());
}

#[test]
fn runner_move_refuses_a_preclosed_source_without_changing_either_file() {
    let fixture = Fixture::new();
    close(&fixture.context(), SOURCE);
    fixture.refuses_unchanged(&request(FORWARD), "session_retired:");
}

#[test]
fn runner_move_refuses_a_preclosed_destination_without_changing_either_file() {
    let fixture = Fixture::new();
    close(&fixture.context(), DESTINATION);
    fixture.refuses_unchanged(&request(FORWARD), "session_retired:");
}

// If the read-only check is absent, activation still has to refuse.
#[test]
fn a_preclosed_name_never_leaves_a_started_plan_or_chat_changes() {
    for id in [SOURCE, DESTINATION] {
        let fixture = Fixture::new();
        close(&fixture.context(), id);
        let before = images(&fixture);
        let error = fixture.run(&request(FORWARD)).unwrap_err();
        assert!(error.starts_with("session_retired:"), "{error}");
        assert_eq!(images(&fixture), before);
    }
}

fn retire_while_staging(id: &'static str) {
    let fixture = Fixture::new();
    let expected = Fixture::from_bytes(&fixture.bytes());
    close(&expected.context(), id);
    let path = fixture.path("context.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            close(&Connection::open(path).unwrap(), id)
        }));
    });
    let error = fixture.run(&request(FORWARD)).unwrap_err();
    assert!(error.starts_with("session_retired:"), "{error}");
    assert_eq!(images(&fixture), images(&expected));
}

#[test]
fn runner_start_refuses_a_source_closed_while_staging() {
    retire_while_staging(SOURCE);
}

#[test]
fn runner_start_refuses_a_destination_closed_while_staging() {
    retire_while_staging(DESTINATION);
}

fn decide(conn: &mut Connection, id: &str) -> Done {
    let mut decisions = mark(
        conn,
        vec![ToMark {
            session: id.to_owned(),
            agent: AGENT.to_owned(),
            named: [AGENT.to_owned()].into_iter().collect(),
            holders: Vec::new(),
        }],
        &[],
        None,
        1,
    )
    .unwrap();
    assert_eq!(decisions.len(), 1);
    decisions.pop().unwrap().1
}

#[test]
fn retire_waits_for_both_names_at_every_started_move_boundary() {
    let _clock = writer::fixed_clock(writer::Clock::Stop, 1);
    let seed = Fixture::new();
    let bytes = seed.bytes();
    let req = request(FORWARD);
    let plan = runner::progress_key("opencode2", SOURCE);
    let mut held = 0;
    let mut after_finish = 0;
    for cut in 0..100 {
        let fixture = Fixture::from_bytes(&bytes);
        CRASH_AFTER.with_borrow_mut(|crash| *crash = Some(cut));
        let result = fixture.run(&req);
        CRASH_AFTER.with_borrow_mut(|crash| *crash = None);
        let mut conn = fixture.context();
        match result {
            Err(error) if error.starts_with(MOVE_INCOMPLETE) => {
                held += 1;
                assert_eq!(retire_rows::plan_epoch(&conn).unwrap(), 1);
                let progress = crate::move_batches::record(&conn, &plan).unwrap().unwrap();
                after_finish += usize::from(progress["state"] == "done");
                for id in [SOURCE, DESTINATION] {
                    assert_eq!(
                        decide(&mut conn, id),
                        Done::LeftStored(MOVE_UNFINISHED),
                        "{id} at cut {cut}"
                    );
                    assert_eq!(
                        retire_rows::unfinished_plans(&conn, id).unwrap(),
                        vec![plan.clone()]
                    );
                    assert!(!retire_rows::closed_chat(&conn, id).unwrap());
                }
            }
            Err(error) => assert!(
                error.ends_with("simulated process exit after commit"),
                "{error}"
            ),
            Ok(_) => {
                assert_eq!(retire_rows::plan_epoch(&conn).unwrap(), 2);
                for id in [SOURCE, DESTINATION] {
                    assert_eq!(decide(&mut conn, id), Done::Deleted);
                    assert!(retire_rows::unfinished_plans(&conn, id).unwrap().is_empty());
                }
                assert!(held > 2);
                // Replay's finish, then the sessions.db save.
                assert_eq!(after_finish, 2);
                return;
            }
        }
    }
    panic!("the boundary walk never reached the final move");
}

#[test]
fn final_fence_fault_holds_the_move_and_does_not_take_back_destination_state() {
    for id in [SOURCE, DESTINATION] {
        let fixture = Fixture::new();
        let path = fixture.path("context.db");
        let state = fixture.path("sessions.db");
        let before = std::rc::Rc::new(std::cell::RefCell::new(None));
        let saved = before.clone();
        let req = request(FORWARD);
        let target = req.session.clone();
        runner::BEFORE_FINAL_FENCE.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move || {
                close(&Connection::open(path).unwrap(), id);
                *saved.borrow_mut() = Store::open(&state)
                    .unwrap()
                    .load(&target)
                    .unwrap()
                    .move_reply;
            }));
        });
        let (result, logs) = crate::test_log::logged(|| fixture.run(&req));
        let error = result.unwrap_err();
        assert!(error.starts_with(MOVE_INCOMPLETE), "{error}");
        assert!(
            logs.contains("a retire closed a chat while its runner move was unfinished"),
            "{logs}"
        );
        assert!(logs.contains(id), "{logs}");
        for (harness, id) in [("opencode2", SOURCE), ("claude-code", DESTINATION)] {
            assert_eq!(fixture.fence(harness, id)["state"], "moving");
            assert_eq!(
                retire_rows::unfinished_plans(&fixture.context(), id)
                    .unwrap()
                    .len(),
                1
            );
        }
        let after = Store::open(&fixture.path("sessions.db"))
            .unwrap()
            .load(&req.session)
            .unwrap()
            .move_reply
            .unwrap();
        assert_eq!(after.reply, before.borrow().as_ref().unwrap().reply);
        assert_eq!(after.checksum, before.borrow().as_ref().unwrap().checksum);
    }
}

#[test]
fn legacy_same_name_runner_stage_takes_back_its_saved_state_when_retire_closes_before_final_fence()
{
    const MARKER: &str = "saved-session-payload-marker-6af415";
    let fixture = Fixture::new();
    let req: MoveRequest = serde_json::from_value(json!({
        "session":{"runner":"target-runner","harness":"opencode2","session":"shared"},
        "source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "context_window":100_000,"output_reserve":1_000,"now":10,
        "newest":{"ordinal":1,"mid":"same-1","digest":"synthetic"},
        "messages":[{"mid":"same-1","entry":1,"source_entry":1}]
    }))
    .unwrap();
    let target = req.session.clone();
    let path = fixture.path("context.db");
    let sessions = fixture.path("sessions.db");
    runner::BEFORE_FINAL_FENCE.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            assert!(Store::open(&sessions).unwrap().has_rows(&target).unwrap());
            // Mark the persisted payload (not its primary key), so the
            // test checks that take-back overwrites the saved state's bytes.
            let conn = Connection::open(&sessions).unwrap();
            assert_eq!(conn.execute(
                "UPDATE sessions SET state=json_set(state,'$.pending_keep',json_array(json_array(?4,'part')))
                 WHERE runner=?1 AND harness=?2 AND session=?3",
                params![target.runner, target.harness, target.session, MARKER],
            ).unwrap(), 1);
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
            assert!(std::fs::read(&sessions).unwrap().windows(MARKER.len()).any(|bytes| bytes == MARKER.as_bytes()));
            close(&Connection::open(path).unwrap(), &target.session);
        }));
    });
    let error = run_legacy_runner_stage(&fixture, &req).unwrap_err();
    assert!(error.starts_with("session_retired:"), "{error}");
    assert!(!Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .has_rows(&req.session)
        .unwrap());
    assert!(value(
        &fixture,
        &fence_key(&req.session.harness, &req.session.session)
    )
    .is_none());
    let path = fixture.path("sessions.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert!(!std::fs::read(path)
        .unwrap()
        .windows(MARKER.len())
        .any(|bytes| bytes == MARKER.as_bytes()));
}

#[tokio::test(start_paused = true)]
async fn parked_runner_move_holds_retire_across_restart_until_the_same_request_finishes() {
    let fixture = Fixture::new();
    let req = request(FORWARD);
    exit_after_phase("finish");
    let failure = fixture.run(&req).unwrap_err();
    assert!(failure.starts_with(MOVE_INCOMPLETE), "{failure}");

    let make_retire = || {
        let listing = complete(vec![opened(AGENT, AGENT, "opencode2", SOURCE)], true);
        let host = Arc::new(TestHost::new(fixture.context(), fixture.0.path()));
        Retire::new(Listed::with([listing]), host)
    };
    let parked = make_retire();
    parked.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    parked.check().await;
    let expected = vec![(SOURCE.to_owned(), MOVE_UNFINISHED.to_owned())];
    assert_eq!(
        retire_rows::left_stored(&fixture.context()).unwrap(),
        expected
    );
    drop(parked);
    let restarted = make_retire();
    restarted.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    restarted.check().await;
    assert!(!retire_rows::closed_chat(&fixture.context(), SOURCE).unwrap());
    assert_eq!(
        retire_rows::left_stored(&fixture.context()).unwrap(),
        expected
    );

    fixture.run(&req).unwrap();
    let kept = chat_rows(&fixture, DESTINATION);
    tokio::time::advance(REPEAT_AFTER).await;
    restarted.check().await;
    // A held decision forgets its previous sightings. The completed move
    // leaves the listed chat eligible for an ordinary two-read proof again.
    tokio::time::advance(REPEAT_AFTER).await;
    restarted.check().await;
    assert!(retire_rows::closed_chat(&fixture.context(), SOURCE).unwrap());
    assert!(chat_rows(&fixture, SOURCE)
        .iter()
        .all(|(_, rows)| rows.is_empty()));
    assert_eq!(chat_rows(&fixture, DESTINATION), kept);
}

#[tokio::test(start_paused = true)]
async fn upgrade_holds_an_unindexed_started_move_and_rerun_adopts_both_names() {
    for phase in ["stage/ready", "finish"] {
        let fixture = Fixture::new();
        let req = request(FORWARD);
        let progress = runner::progress_key("opencode2", SOURCE);
        exit_after_phase(phase);
        assert!(fixture.run(&req).unwrap_err().starts_with(MOVE_INCOMPLETE));
        let ids = [SOURCE.to_owned(), DESTINATION.to_owned()];
        // The earlier build committed provisional records for both chat
        // names and saved replay progress, but had no retire index or epoch.
        let conn = fixture.context();
        retire_rows::unname_plan(&conn, &ids, &progress).unwrap();
        conn.execute(
            "DELETE FROM schema_migrations_meta WHERE key=?1",
            [retire_rows::PLAN_EPOCH_KEY],
        )
        .unwrap();
        drop(conn);

        let open = || {
            let listing = complete(
                vec![
                    opened(AGENT, AGENT, "opencode2", SOURCE),
                    opened(AGENT, AGENT, "claude-code", DESTINATION),
                ],
                true,
            );
            Retire::new(
                Listed::with([listing]),
                Arc::new(TestHost::new(fixture.context(), fixture.0.path())),
            )
        };
        for _ in 0..2 {
            let retire = open();
            retire.check().await;
            tokio::time::advance(REPEAT_AFTER).await;
            retire.check().await;
            let conn = fixture.context();
            let left = retire_rows::left_stored(&conn).unwrap();
            for id in &ids {
                assert!(
                    left.contains(&(id.clone(), MOVE_UNFINISHED.to_owned())),
                    "{phase} {id}: {left:?}"
                );
                assert!(retire_rows::unfinished_plans(&conn, id).unwrap().is_empty());
            }
        }

        let path = fixture.path("context.db");
        let adopted = progress.clone();
        runner::BEFORE_FINAL_FENCE.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move || {
                let conn = Connection::open(path).unwrap();
                for id in [SOURCE, DESTINATION] {
                    assert_eq!(
                        retire_rows::unfinished_plans(&conn, id).unwrap(),
                        vec![adopted.clone()]
                    );
                }
            }));
        });
        fixture.run(&req).unwrap();
        for id in &ids {
            assert!(retire_rows::unfinished_plans(&fixture.context(), id)
                .unwrap()
                .is_empty());
        }
        let source = SessionRef::new(RUNNER, "opencode2", SOURCE);
        retire_listed(&fixture, &[&source, &req.session]).await;
    }
}

fn chain(a: &str, c: &str) -> (Fixture, SessionRef, MoveRequest) {
    let fixture = Fixture::new();
    let mut first = request(FORWARD);
    first.session.session = a.to_owned();
    fixture.run(&first).unwrap();
    let mut last = request(REVERSE);
    last.source_session = Some(a.to_owned());
    last.session.session = c.to_owned();
    fixture.run(&last).unwrap();
    assert!(fixture
        .fence(&last.session.harness, c)
        .get("previous_move")
        .is_some());
    (fixture, first.session, last)
}

fn value(fixture: &Fixture, key: &str) -> Option<String> {
    fixture
        .context()
        .query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
}

async fn retire_listed(fixture: &Fixture, chats: &[&SessionRef]) {
    let listing = complete(
        chats
            .iter()
            .map(|key| opened(AGENT, AGENT, &key.harness, &key.session))
            .collect(),
        true,
    );
    let host = Arc::new(TestHost::new(fixture.context(), fixture.0.path()));
    let retire = Retire::new(Listed::with([listing]), host);
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    for chat in chats {
        assert!(
            retire_rows::closed_chat(&fixture.context(), &chat.session).unwrap(),
            "{chat:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn retiring_only_the_finished_moves_source_leaves_its_live_destination_unchanged() {
    let (fixture, a, moved) = chain("middle-a", "final-c");
    let c = &moved.session;
    let a_fence = fence_key(&a.harness, &a.session);
    let a_progress = runner::progress_key(&a.harness, &a.session);
    let c_fence = fence_key(&c.harness, &c.session);
    assert!(value(&fixture, &a_progress).is_some());
    let c_before = value(&fixture, &c_fence).unwrap();
    let rows = chat_rows(&fixture, &c.session);
    retire_listed(&fixture, &[&a]).await;
    assert!(value(&fixture, &a_fence).is_none());
    assert!(value(&fixture, &a_progress).is_none());
    assert_eq!(value(&fixture, &c_fence), Some(c_before));
    assert_eq!(chat_rows(&fixture, &c.session), rows);

    let module = crate::module::Module::new(
        crate::retire::tests::setup_tests::Client::default(),
        Settings::default(),
        Some(ContextDb::open(&fixture.path("context.db")).unwrap()),
        Some(Store::open(&fixture.path("sessions.db")).unwrap()),
    );
    assert_eq!(module.hold_closed_chats().unwrap(), 1);
    let route = Route {
        session: c.clone(),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let setup = SetupRequest::new(
        moved.preset,
        moved.model,
        moved.context_window,
        moved.output_reserve,
        moved.rules,
        vec![],
        moved.now,
    )
    .with_newest(moved.newest);
    assert!(module.setup(route, setup).is_ok());
}

#[tokio::test(start_paused = true)]
async fn retiring_only_the_finished_moves_destination_clears_the_receipt_not_its_source_fence() {
    let (fixture, a, moved) = chain("middle-a", "final-c");
    let c = &moved.session;
    let old = fence_key(&a.harness, &a.session);
    let source_before = value(&fixture, &old).unwrap();
    let store = Store::open(&fixture.path("sessions.db")).unwrap();
    assert!(store.load(c).unwrap().move_reply.is_some());
    assert!(chat_rows(&fixture, &c.session)
        .iter()
        .any(|(_, rows)| !rows.is_empty()));
    retire_listed(&fixture, &[c]).await;
    assert!(value(&fixture, &fence_key(&c.harness, &c.session)).is_none());
    assert!(store.load(c).is_none());
    assert!(chat_rows(&fixture, &c.session)
        .iter()
        .all(|(_, rows)| rows.is_empty()));
    assert_eq!(value(&fixture, &old), Some(source_before));
}

#[tokio::test(start_paused = true)]
async fn retiring_both_finished_move_names_works_in_either_delete_order() {
    for (a, c) in [("a-first", "z-last"), ("z-last", "a-first")] {
        let (fixture, a, moved) = chain(a, c);
        let c = &moved.session;
        retire_listed(&fixture, &[&a, c]).await;
        for key in [&a, c] {
            assert!(value(&fixture, &fence_key(&key.harness, &key.session)).is_none());
        }
        assert!(value(&fixture, &runner::progress_key(&a.harness, &a.session)).is_none());
    }
}

fn move_metadata(fixture: &Fixture) -> std::collections::BTreeMap<String, String> {
    let conn = fixture.context();
    let mut statement = conn
        .prepare("SELECT key,value FROM schema_migrations_meta WHERE key>=?1 AND key<?2")
        .unwrap();
    let mut found = std::collections::BTreeMap::new();
    for prefix in crate::retire::metadata::move_families()
        .into_iter()
        .chain([crate::move_batches::BATCH_PREFIX])
    {
        let upper = format!("{};", prefix.trim_end_matches(':'));
        found.extend(
            statement
                .query_map(params![prefix, upper], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap(),
        );
    }
    found
}

#[tokio::test(start_paused = true)]
async fn every_subset_of_a_move_chain_loses_only_its_own_metadata() {
    let source = SessionRef::new(RUNNER, "opencode2", SOURCE);
    for selected in 1..8 {
        let (fixture, a, moved) = chain("middle-a", "final-c");
        let names = [&source, &a, &moved.session];
        let picked: Vec<_> = names
            .into_iter()
            .enumerate()
            .filter_map(|(i, name)| (selected & (1 << i) != 0).then_some(name))
            .collect();
        let mut expected = move_metadata(&fixture);
        retire_listed(&fixture, &picked).await;
        for name in picked {
            assert!(expected
                .remove(&fence_key(&name.harness, &name.session))
                .is_some());
            expected.remove(&runner::progress_key(&name.harness, &name.session));
        }
        assert_eq!(move_metadata(&fixture), expected, "selected {selected:03b}");
    }
}

fn cut_move(fixture: &Fixture, request: &MoveRequest, cut: usize) -> Result<Moved, String> {
    CRASH_AFTER.with_borrow_mut(|crash| *crash = Some(cut));
    let result = fixture.run(request);
    CRASH_AFTER.with_borrow_mut(|crash| *crash = None);
    result
}

#[test]
fn both_names_wait_at_every_boundary_of_a_move_and_its_rerun_with_or_without_the_index() {
    let _clock = writer::fixed_clock(writer::Clock::Stop, 1);
    let bytes = Fixture::new().bytes();
    let request = request(FORWARD);
    let plan = runner::progress_key("opencode2", SOURCE);
    let names = [SOURCE.to_owned(), DESTINATION.to_owned()];
    let mut checked = 0;
    for first in 0..80 {
        let fixture = Fixture::from_bytes(&bytes);
        match cut_move(&fixture, &request, first) {
            Ok(_) => {
                assert!(
                    checked > 4,
                    "the walk did not reach the parked move's boundaries"
                );
                return;
            }
            Err(error) if error.starts_with(MOVE_INCOMPLETE) => {}
            Err(error) => {
                assert!(
                    error.ends_with("simulated process exit after commit"),
                    "first {first}: {error}"
                );
                continue;
            }
        }
        let parked = fixture.bytes();
        let mut finished = false;
        for second in 0..80 {
            let rerun = Fixture::from_bytes(&parked);
            match cut_move(&rerun, &request, second) {
                Ok(_) => {
                    finished = true;
                    break;
                }
                Err(error) if error.starts_with(MOVE_INCOMPLETE) => {}
                Err(error) => {
                    assert!(
                        error.ends_with("simulated process exit after commit"),
                        "first {first}, second {second}: {error}"
                    );
                    continue;
                }
            }
            let state = rerun.bytes();
            // An earlier build saved the move without an index name. Test
            // both shapes from copies of each committed replay position.
            for strip_index in [false, true] {
                let at_cut = Fixture::from_bytes(&state);
                let mut conn = at_cut.context();
                if strip_index {
                    retire_rows::unname_plan(&conn, &names, &plan).unwrap();
                }
                for id in &names {
                    assert_eq!(
                        decide(&mut conn, id),
                        Done::LeftStored(MOVE_UNFINISHED),
                        "first {first}, second {second}, strip {strip_index}, {id}"
                    );
                }
            }
            checked += 1;
        }
        assert!(
            finished,
            "the rerun never finished after the first cut {first}"
        );
    }
    panic!("the first move never finished");
}

#[tokio::test(start_paused = true)]
async fn retirement_clears_the_source_after_a_real_runner_stage_is_refused_or_abandoned() {
    const MARKER: &str = "Summary tier two";
    for closes_during_stage in [false, true] {
        let fixture = Fixture::new();
        fixture
            .context()
            .pragma_update(None, "secure_delete", 0)
            .unwrap();
        let req = request(FORWARD);
        let progress = runner::progress_key("opencode2", SOURCE);
        let (low, high) = crate::move_batches::batch_bounds(&progress);
        let scratch = |conn: &Connection| {
            conn.query_row(
                "SELECT count(*) FROM schema_migrations_meta WHERE key>=?1 AND key<?2",
                params![low, high],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        if closes_during_stage {
            let path = fixture.path("context.db");
            crate::move_in::tests::at_next_commit("stage/batch", move || {
                close(&Connection::open(path).unwrap(), SOURCE)
            });
        } else {
            exit_after_phase("stage/batch");
        }
        let error = fixture.run(&req).unwrap_err();
        let conn = fixture.context();
        if closes_during_stage {
            assert!(error.starts_with("session_retired:"), "{error}");
        } else {
            assert!(
                error.ends_with("simulated process exit after commit"),
                "{error}"
            );
            assert!(scratch(&conn) > 0);
            assert_eq!(
                crate::move_batches::record(&conn, &progress)
                    .unwrap()
                    .unwrap()["state"],
                "staging"
            );
            close(&conn, SOURCE);
        }
        // The deleting decision is already on disk. Resume through the
        // same restart path as a serving module, with no in-memory holders.
        let host = Arc::new(TestHost::new(conn, fixture.0.path()));
        let retire = Retire::new(
            crate::retire::tests::support_tests::nothing_listed(),
            Arc::clone(&host),
        );
        retire.check().await;
        let conn = host.conn.lock().unwrap();
        assert_eq!(scratch(&conn), 0);
        assert!(crate::move_batches::record(&conn, &progress)
            .unwrap()
            .is_none());
        assert_eq!(
            retire_rows::decided(&conn, SOURCE).unwrap().unwrap().0,
            "deleted"
        );
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let image = std::fs::read(fixture.path("context.db")).unwrap();
        assert!(!image
            .windows(MARKER.len())
            .any(|piece| piece == MARKER.as_bytes()));
    }
}
