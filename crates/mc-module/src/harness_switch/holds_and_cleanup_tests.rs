//! A worker is made only after the gate was read under the worker-map lock;
//! a runner's "not this caller" in either word; service records of an
//! unknown version; a record that could not be taken back; and the guards
//! of the move's quiescence and its sticky holds.

use super::*;

fn names() -> [(String, String); 2] {
    [
        ("opencode2".to_owned(), "oc-synthetic".to_owned()),
        ("claude-code".to_owned(), "cc-synthetic".to_owned()),
    ]
}

/// Stop the next tool call for `chat` after it passed admission and before
/// it takes the worker-map lock.
fn stop_tool_after_admit(
    chat: SessionRef,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (reached, here) = tokio::sync::oneshot::channel();
    let (release, until) = tokio::sync::oneshot::channel();
    *crate::module::AFTER_TOOL_ADMIT.lock().unwrap() = Some((chat, reached, until));
    (here, release)
}

/// Regression test: a tool call passes admission while the names are free,
/// then waits; the move takes and upgrades its hold with no worker of the
/// new chat present, and stops in its store task. Released, the call must
/// not make a worker: it reads the gate again under the worker-map lock and
/// gets the gate's refusal. No worker of the new chat is there during or
/// after the move.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn final_l4_tool_admitted_before_the_hold_creates_a_worker_after_quiescence() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    let other = SessionRef::new("broca", "claude-code", "cc-synthetic");
    let (tool_reached, release_tool) = stop_tool_after_admit(other.clone());
    let tool_module = fixture.module.clone();
    let tool_route = route(other);
    let tool = tokio::spawn(async move {
        tool_module
            .tool_at(
                &tool_route,
                "ctx_reduce",
                json!({"drop": "1"}),
                false,
                std::time::Instant::now(),
            )
            .await
    });
    tool_reached.await.unwrap();
    let (release_store, store_reached) = stop_store_work();
    let run_module = fixture.module.clone();
    let run =
        tokio::spawn(async move { outcome_module(&run_module, MOVE_RUN, &forward("s1")).await });
    store_reached.await.unwrap();
    release_tool.send(()).unwrap();
    let tool_answer = tool.await.unwrap();
    assert!(
        matches!(&tool_answer, Err(crate::module::ModuleError::Gated(gated)) if gated.code == crate::agent_data::SESSION_MOVING),
        "{tool_answer:?}"
    );
    assert!(
        !fixture.module.has_worker("claude-code", "cc-synthetic"),
        "an admitted tool made a worker while the move held the chat"
    );
    release_store.send(()).unwrap();
    assert_eq!(run.await.unwrap().unwrap()["state"], "done");
    assert!(!fixture.module.has_worker("claude-code", "cc-synthetic"));
}

/// The chat's `context.recent` read, for a chat that has no worker: under
/// every hold that stops serving (a switch's run, an agent-data move, a move
/// on this computer) it gets the gate's refusal and makes no worker; under
/// a check's reservation, which keeps serving, it is read as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_context_read_of_a_held_chat_with_no_worker_makes_none() {
    let _serial = SERIAL.lock().await;
    let recent = || crate::context_read::Recent {
        harness: "opencode2".into(),
        session: "oc-synthetic".into(),
        budget: 4096,
    };
    for hold in ["switch run", "agent-data move", "move on this computer"] {
        let fixture = Fixture::new();
        let _guard = match hold {
            "switch run" => Some(
                fixture
                    .module
                    .journal()
                    .hold_for_switch(&names(), SwitchKind::Run, &destination())
                    .unwrap(),
            ),
            "agent-data move" => {
                fixture
                    .module
                    .journal()
                    .change(|contents| {
                        contents
                            .session_mut("thalamus", "opencode2", "oc-synthetic")
                            .moving = Some(crate::agent_data::journal::Moving {
                            cut: "0123456789abcdef0123456789abcdef".into(),
                            state: crate::agent_data::journal::MovingState::Frozen,
                        });
                    })
                    .unwrap();
                None
            }
            _ => {
                assert_eq!(
                    fixture.settle(MOVE_CHECK, &forward("s1")).await,
                    Ok(ok_check())
                );
                interrupt_next_move();
                assert_eq!(
                    fixture
                        .outcome(MOVE_RUN, &forward("s1"))
                        .await
                        .unwrap_err()
                        .code,
                    MOVE_INCOMPLETE
                );
                None
            }
        };
        let refusal = fixture.module.recent(recent()).await.unwrap_err();
        assert_eq!(
            refusal.code,
            crate::agent_data::SESSION_MOVING,
            "{hold}: {refusal:?}"
        );
        assert!(
            !fixture.module.has_worker("opencode2", "oc-synthetic"),
            "{hold}: a read made a worker of a held chat"
        );
    }
    let fixture = Fixture::new();
    let _check = fixture
        .module
        .journal()
        .hold_for_switch(&names(), SwitchKind::Check, &destination())
        .unwrap();
    let read = fixture.module.recent(recent()).await;
    assert!(read.is_ok(), "{read:?}");
    assert!(fixture.module.has_worker("opencode2", "oc-synthetic"));
}

/// A person's stop of a chat a switch is moving makes no worker, and its
/// answer is the one a chat an agent-data move holds gets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_a_move_makes_no_worker_and_answers_as_for_a_moving_chat() {
    let _serial = SERIAL.lock().await;
    let key = || {
        cortexkit_role_tool_provider::stop_session::SessionKey::new(
            "thalamus-harness",
            "claude-code",
            "cc-synthetic",
        )
    };
    let switched = Fixture::new();
    let _guard = switched
        .module
        .journal()
        .hold_for_switch(&names(), SwitchKind::Run, &destination())
        .unwrap();
    let during_switch = switched.module.stop_session(key(), "r1".into()).await;
    assert!(!switched.module.has_worker("claude-code", "cc-synthetic"));

    let agent_data = Fixture::new();
    agent_data
        .module
        .journal()
        .change(|contents| {
            contents
                .session_mut("thalamus-harness", "claude-code", "cc-synthetic")
                .moving = Some(crate::agent_data::journal::Moving {
                cut: "0123456789abcdef0123456789abcdef".into(),
                state: crate::agent_data::journal::MovingState::Frozen,
            });
        })
        .unwrap();
    let during_agent_data = agent_data.module.stop_session(key(), "r1".into()).await;
    assert_eq!(
        serde_json::to_value(&*during_switch).unwrap(),
        serde_json::to_value(&*during_agent_data).unwrap()
    );
}

/// Thalamus's `caller_forbidden` is a runner's "not this caller" like
/// `compaction_not_permitted`: `list_forbidden`, with the code as the
/// cause, nothing written and no hold left.
#[tokio::test]
async fn final_f6_caller_forbidden_is_list_forbidden() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let before = fixture.dump();
    let request = params(
        "caller-forbidden",
        "list-caller-forbidden",
        FORWARD.as_bytes(),
    );
    let refusal = fixture.outcome(MOVE_CHECK, &request).await.unwrap_err();
    assert_eq!(refusal.code, list::LIST_FORBIDDEN, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"cause": "caller_forbidden"})));
    assert_eq!(fixture.dump(), before);
    for chat in [source(), destination()] {
        assert!(!fixture.gate().switch_held(&chat.harness, &chat.session));
        assert_eq!(fixture.gate().check(&chat), Ok(()));
    }
}

/// A runner that serves both chats can refuse the list for the new chat,
/// which has not started: the old chat's route serves the same list. With
/// two runners, or when the request already names the old chat, the refusal
/// stands and no other chat is asked.
#[tokio::test]
async fn a_list_the_new_chat_is_refused_comes_from_the_old_chat_of_the_same_runner() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let id = "list-on-the-old-chat";
    fixture
        .lists
        .lists
        .lock()
        .unwrap()
        .insert(id.into(), FORWARD.as_bytes().to_vec());
    let request = |id: &str, source_runner: &str, served_by: &str, bytes: &[u8]| -> MoveParams {
        let mut call = params("one-runner", id, bytes);
        call["source"]["runner"] = source_runner.into();
        call["list"]["served_by"] = served_by.into();
        serde_json::from_value(call).unwrap()
    };
    let pages = || fixture.lists.pages.swap(0, Ordering::SeqCst);
    let list = FORWARD.as_bytes();
    let same = destination().runner.clone();

    let read = read_list(&fixture.module, &request(id, &same, "destination", list)).await;
    assert_eq!(read.unwrap().session, destination());
    assert_eq!(pages(), 2);

    // Another list than the request names is refused on that route, too.
    let longer = [list, b" "].concat();
    let read = read_list(&fixture.module, &request(id, &same, "destination", &longer)).await;
    assert_eq!(read.unwrap_err().code, list::LIST_MISMATCH);
    assert_eq!(pages(), 2);

    let read = read_list(
        &fixture.module,
        &request(id, "thalamus", "destination", list),
    )
    .await;
    assert_eq!(read.unwrap_err().code, list::LIST_FORBIDDEN);
    assert_eq!(pages(), 1);

    let forbidden = request("list-forbidden", &same, "source", list);
    let refusal = read_list(&fixture.module, &forbidden).await.unwrap_err();
    assert_eq!(refusal.code, list::LIST_FORBIDDEN);
    assert_eq!(pages(), 1);

    // A list the runner no longer has is gone on every route.
    let gone = request("no-such-list", &same, "destination", list);
    let refusal = read_list(&fixture.module, &gone).await.unwrap_err();
    assert_eq!(refusal.code, list::LIST_GONE);
    assert_eq!(pages(), 1);
}

/// Write the service record with `version` naming this request's new chat
/// and `list_sha256`.
fn write_record_version(fixture: &Fixture, version: u64, list_sha256: &str) {
    write_service_record(
        fixture,
        serde_json::to_value(destination_chat()).unwrap(),
        list_sha256,
    );
    let mut record: Value = serde_json::from_str(&service_record(fixture).unwrap()).unwrap();
    record["version"] = version.into();
    Connection::open(fixture.path("context.db"))
        .unwrap()
        .execute(
            "UPDATE schema_migrations_meta SET value = ?1 WHERE key = ?2",
            rusqlite::params![record.to_string(), record_key("opencode2", "oc-synthetic")],
        )
        .unwrap();
}

/// A service record of a version this build does not know is never this
/// service's. Beside a mover record (here a move the operator's command
/// finished) it is a move made outside the service, with the same list or
/// another; with no mover record it is stale, and the move replaces it.
#[tokio::test]
async fn a_record_of_an_unknown_version_is_never_this_services() {
    let _serial = SERIAL.lock().await;
    let sha = forward("s1")["list"]["sha256"].as_str().unwrap().to_owned();
    let other = format!("{:x}", Sha256::digest(b"another list"));
    for list in [&sha, &other] {
        let fixture = Fixture::new();
        write_record_version(&fixture, 2, list);
        let request: crate::move_in::MoveRequest = serde_json::from_str(FORWARD).unwrap();
        crate::move_in::move_in(
            crate::context_db::ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
            &crate::store::Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
            &crate::pass::Settings::default().into(),
            &request,
        )
        .unwrap();
        let before = fixture.dump();
        let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
        assert_eq!(refusal.code, "session_already_moved", "{list}: {refusal:?}");
        assert_eq!(fixture.dump(), before, "the record was rewritten");
    }
    for list in [&sha, &other] {
        let fixture = Fixture::new();
        write_record_version(&fixture, 2, list);
        assert_eq!(
            fixture.settle(MOVE_CHECK, &forward("s1")).await,
            Ok(ok_check())
        );
        let moved = fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap();
        assert_eq!(moved["state"], "done", "{list}: {moved}");
        let record: Value = serde_json::from_str(&service_record(&fixture).unwrap()).unwrap();
        assert_eq!(record["version"], 1);
        assert_eq!(record["list_sha256"], sha.as_str());
    }
}

/// A refused move whose record could not be taken back keeps both names
/// held and answers `chat_held` (`cleanup_failed`, `rerun: true`); the next
/// operation takes the record back first and frees the names. When that
/// write fails again the names stay held.
#[tokio::test]
async fn a_record_that_could_not_be_taken_back_keeps_both_names_held() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    // The mover refuses before any write: the new chat is occupied.
    crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(&destination(), &crate::store::Durable::default())
        .unwrap();
    FAIL_TAKE_BACK.store(1, Ordering::SeqCst);
    let refusal = fixture.outcome(MOVE_RUN, &forward("s1")).await.unwrap_err();
    assert_eq!(refusal.code, CHAT_HELD, "{refusal:?}");
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "cleanup_failed", "rerun": true}))
    );
    assert!(service_record(&fixture).is_some());
    for chat in [source(), destination()] {
        assert_eq!(
            fixture.gate().check(&chat).unwrap_err().code,
            crate::agent_data::SESSION_MOVING
        );
    }
    // The next operation's write fails too: still held.
    FAIL_TAKE_BACK.store(1, Ordering::SeqCst);
    let refusal = fixture.call(MOVE_CHECK, &forward("s2")).await.unwrap_err();
    assert_eq!(
        refusal.detail,
        Some(json!({"cause": "cleanup_failed", "rerun": true}))
    );
    assert!(fixture.gate().check(&source()).is_err());
    // Then it succeeds: the stale record is gone, the names are free, and
    // the check goes on as any check.
    let answer = fixture.outcome(MOVE_CHECK, &forward("s3")).await;
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(service_record(&fixture), None);
    for chat in [source(), destination()] {
        assert_eq!(fixture.gate().check(&chat), Ok(()));
        assert!(!fixture.gate().switch_held(&chat.harness, &chat.session));
    }
}

/// A sticky hold is never replaced by a second hold on the same names.
#[tokio::test]
async fn a_second_hold_cannot_replace_a_sticky_one() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let first = fixture
        .module
        .journal()
        .hold_for_switch(&names(), SwitchKind::Run, &destination())
        .unwrap();
    first.stick();
    for kind in [SwitchKind::Check, SwitchKind::Run] {
        let second = fixture
            .module
            .journal()
            .hold_for_switch(&names(), kind, &destination());
        assert!(second.is_none(), "a second hold replaced the sticky hold");
    }
    for chat in [source(), destination()] {
        assert!(fixture.gate().switch_held(&chat.harness, &chat.session));
    }
}

/// A budget that has already ended never reaches the run-hold upgrade, even
/// with no worker to wait for.
#[tokio::test(start_paused = true)]
async fn an_expired_budget_never_upgrades_the_hold() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let upgraded = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&upgraded);
    let parked = fixture
        .module
        .quiesce_chats(&names(), std::time::Duration::ZERO, move || {
            seen.fetch_add(1, Ordering::SeqCst);
        })
        .await;
    assert!(!parked);
    assert_eq!(upgraded.load(Ordering::SeqCst), 0);
}

/// A worker of the new chat's name that went quiet (it gave its place up
/// to what it keeps of the session) is discarded by the move like a parked
/// one. It is another runner's worker of that name, so the new chat itself
/// has no saved state the mover would find occupied.
/// Let a chat's work end. Indexing and saving run on real threads: a paused
/// clock that jumps while they work would end the chat as a quiet one.
async fn settled(fixture: &Fixture, chat: &SessionRef) {
    crate::embedding::circuit_tests::with_running_clock("the chat's work", async {
        fixture.module.idle(chat).await.unwrap();
        fixture.module.search_idle(chat).await.unwrap();
        fixture.module.flush_app_snapshots().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_quiet_worker_of_the_chats_is_discarded_by_the_move() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let quiet = SessionRef::new("broca", "claude-code", "cc-synthetic");
    let mut setup = setup_request();
    setup.statement_epoch = Some("epoch".into());
    setup.statement_seq = Some(1);
    fixture.module.setup(route(quiet.clone()), setup).unwrap();
    settled(&fixture, &quiet).await;
    // A worker goes quiet only once the runner reports the view it was
    // offered as applied: the runner says so in a notice.
    *fixture.lists.applied.lock().unwrap() = fixture.lists.offered.lock().unwrap().last().cloned();
    let mut conditions = cortexkit_role_compaction::notice::Conditions::new(
        cortexkit_role_compaction::setup::ModelRef::new("test", "model"),
        100_000,
        1000,
        cortexkit_role_compaction::rules::ProviderRules::new(
            cortexkit_role_compaction::rules::SignedParts::None,
            cortexkit_role_compaction::rules::EditCost::Suffix,
        ),
    );
    conditions.statement_epoch = Some("epoch".into());
    conditions.statement_seq = Some(2);
    let mut notice = cortexkit_role_compaction::notice::NoticeRequest::new(1, conditions);
    notice.applied_view = fixture
        .lists
        .applied
        .lock()
        .unwrap()
        .as_ref()
        .map(cortexkit_role_compaction::view::View::applied);
    fixture.module.notice(&quiet, notice).unwrap();
    settled(&fixture, &quiet).await;
    // Past the worker's quiet time with no job.
    tokio::time::sleep(std::time::Duration::from_secs(11 * 60)).await;
    assert!(
        fixture.module.worker_is_quiet(&quiet),
        "the fixture's worker did not go quiet"
    );
    assert_eq!(
        settle(&fixture, MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    // Stopped in the store task, after the discard and before the mover
    // and the learning of its records (which drops the old name's worker
    // too): the quiet worker must already be gone.
    let (release, reached) = stop_store_work();
    let module = fixture.module.clone();
    let run = tokio::spawn(async move { outcome_module(&module, MOVE_RUN, &forward("s1")).await });
    reached.await.unwrap();
    assert!(
        !fixture.module.has_worker("claude-code", "cc-synthetic"),
        "a quiet worker was not discarded with the parked ones"
    );
    release.send(()).unwrap();
    let _ = run.await.unwrap();
}

/// The old chat's saved wrap-up target stays with the old chat's state: the
/// mover builds the new chat's state from the list, so nothing of a wrap-up
/// (or its retry timer) starts under the new name after the move, and a
/// person's stop that a move dropped has nothing there to stop.
#[tokio::test]
async fn a_saved_wrapup_target_of_the_old_chat_does_not_move() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let store = crate::store::Store::open(&fixture.path("sessions.db")).unwrap();
    let mut durable = store.load(&source()).unwrap();
    durable.wrapup_target = Some(crate::session::wrapup::Target {
        until: 7,
        last_mid: "oc-6".into(),
        switch: false,
        host: false,
    });
    store.save(&source(), &durable).unwrap();
    assert_eq!(
        fixture.settle(MOVE_CHECK, &forward("s1")).await,
        Ok(ok_check())
    );
    assert_eq!(
        fixture.settle(MOVE_RUN, &forward("s1")).await.unwrap()["state"],
        "done"
    );
    let moved = store.load(&destination()).unwrap();
    assert_eq!(moved.wrapup_target, None);
    assert!(moved.wrapup_retry.is_none());
}
