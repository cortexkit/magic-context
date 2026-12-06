use super::crash_tests::stopped_at;
use super::restore::{dump, restore_file, ARCHIVED, RESTORE};
use super::*;
use crate::agent_data::crash::{self, Mode, Plan};
use crate::move_in::{self, MoveRequest, Moved};
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const LOCAL: &str = "s1";

fn request(touches_source: bool) -> MoveRequest {
    serde_json::from_value(list(touches_source)).unwrap()
}

fn list(touches_source: bool) -> Value {
    let remote = key(LOCAL);
    let other = SessionRef::new("other-runner", "opencode2", "local-move");
    let (from, to) = if touches_source {
        (remote, other)
    } else {
        (other, remote)
    };
    json!({
        "source_harness": from.harness, "source_session": from.session,
        "session": to, "source_runner_entries": true,
        "preset": "head", "model": {"provider": "test", "model": "model"},
        "rules": {"signed_parts": "none", "history_edit_cost": "suffix"},
        "context_window": 100_000, "output_reserve": 1_000, "now": 10,
        "newest": {"ordinal": 1, "mid": "first", "digest": "synthetic"},
        "messages": [{"mid": "first", "entry": 1, "source_entry": 1}]
    })
}

fn run(db: &Path, request: &MoveRequest) -> Result<Moved, String> {
    let state = db.with_file_name("sessions.db");
    move_in::move_in(
        ContextDb::open_for_move(db)?,
        &Store::open_for_move(&state)?,
        &Settings::default().into(),
        request,
    )
}

#[derive(Clone, Copy)]
enum Receiver {
    Install,
    Restore,
}

impl Receiver {
    fn cut(self) -> &'static str {
        match self {
            Self::Install => CUT,
            Self::Restore => RESTORE,
        }
    }

    async fn staged(self, sender: &Machine, receiver: &Machine) {
        seed(&sender.conn(), LOCAL, PROJECT);
        match self {
            Self::Install => {
                sender.send_out(CUT, &[LOCAL]).await;
                receiver.op("import", CUT, &[LOCAL]).await.unwrap();
                sender.release(CUT, &[LOCAL], "machine-b").await;
            }
            Self::Restore => {
                sender.archive(ARCHIVED, &[LOCAL]).await;
                restore_file(&sender.shared, ARCHIVED, RESTORE, LOCAL);
                receiver
                    .restore("import", RESTORE, Some(ARCHIVED), &[LOCAL])
                    .await
                    .unwrap();
            }
        }
    }

    async fn activate(self, machine: &Machine) -> Result<Value, ErrorBody> {
        match self {
            Self::Install => machine.op("activate", CUT, &[LOCAL]).await,
            Self::Restore => {
                machine
                    .restore("activate", RESTORE, Some(ARCHIVED), &[LOCAL])
                    .await
            }
        }
    }
}

struct Boundary {
    reached: oneshot::Receiver<()>,
    release: SyncSender<()>,
}

fn boundary() -> (Boundary, impl FnOnce() + Send + 'static) {
    let (signal, reached) = oneshot::channel();
    let (release, proceed) = mpsc::sync_channel(1);
    (Boundary { reached, release }, move || {
        signal.send(()).unwrap();
        proceed.recv().unwrap();
    })
}

fn moving(
    machine: &Machine,
    touches_source: bool,
    after_state_save: Option<impl FnOnce() + Send + 'static>,
) -> (Boundary, JoinHandle<Result<Moved, String>>) {
    let db = machine.db.clone();
    let request = request(touches_source);
    let (before, pause) = boundary();
    let task = tokio::task::spawn_blocking(move || {
        crate::move_batches::AFTER_STAGE_CHECKSUM
            .with_borrow_mut(|hook| *hook = Some(Box::new(pause)));
        if let Some(after_state_save) = after_state_save {
            move_in::tests::at_next_commit("runner/state_save", after_state_save);
        }
        run(&db, &request)
    });
    (before, task)
}

async fn at_move_boundary(
    reached: &mut oneshot::Receiver<()>,
    task: &mut JoinHandle<Result<Moved, String>>,
) {
    tokio::select! {
        result = reached => result.unwrap(),
        result = task => panic!("the mover ended before its boundary: {result:?}"),
    }
}

fn progress(request: &MoveRequest) -> String {
    move_in::runner_progress_key(
        request.source_harness.as_deref().unwrap(),
        request.source_session.as_deref().unwrap(),
    )
}

fn image(machine: &Machine, scratch: Option<&str>) -> (Vec<String>, Vec<String>, Vec<u8>) {
    let mut context = dump(&machine.conn());
    if let Some(key) = scratch {
        let progress = format!("schema_migrations_meta [Text({key:?}),");
        let batches = format!(
            "schema_migrations_meta [Text(\"{}{key}:",
            crate::move_batches::BATCH_PREFIX
        );
        context.retain(|line| !line.starts_with(&progress) && !line.starts_with(&batches));
    }
    let sessions = dump(&Connection::open(machine.db.with_file_name("sessions.db")).unwrap());
    let journal = std::fs::read(journal_file::path(&machine.db)).unwrap_or_default();
    (context, sessions, journal)
}

async fn receiver_claims_first(receiver: Receiver, touches_source: bool) {
    let (sender, destination) = machines(&[LOCAL]);
    let request = request(touches_source);
    let (mut before_ready, mut mover) = moving(&destination, touches_source, None::<fn()>);
    at_move_boundary(&mut before_ready.reached, &mut mover).await;
    receiver.staged(&sender, &destination).await;
    let claimed = Plan::at("activate claimed", 0, Mode::Pause);
    let key = progress(&request);
    let activation = crash::PLAN.scope(Arc::clone(&claimed), receiver.activate(&destination));
    tokio::pin!(activation);
    tokio::select! {
        () = claimed.reached() => {},
        result = &mut activation => panic!("the install ended before claiming: {result:?}"),
    }
    let before = image(&destination, Some(&key));
    before_ready.release.send(()).unwrap();
    let error = mover.await.unwrap().unwrap_err();
    let after = image(&destination, None);
    assert!(error.starts_with("chat_held:"), "{error}");
    assert!(error.contains("nothing of the chat was changed"), "{error}");
    assert_eq!(before, after, "the refused mover left changes or scratch");
    claimed.go_on();
    activation.await.unwrap();
    assert_eq!(sender.fingerprint(LOCAL), destination.fingerprint(LOCAL));
}

#[tokio::test]
async fn install_claim_excludes_a_command_at_the_destination_fence() {
    receiver_claims_first(Receiver::Install, false).await;
}

#[tokio::test]
async fn restore_claim_excludes_a_command_at_the_source_fence() {
    receiver_claims_first(Receiver::Restore, true).await;
}

#[tokio::test]
async fn install_keeps_its_claim_after_context_replay_until_runner_state_is_cleared() {
    let (sender, destination) = machines(&[LOCAL]);
    let request = request(false);
    let (mut before_ready, mut mover) = moving(&destination, false, None::<fn()>);
    at_move_boundary(&mut before_ready.reached, &mut mover).await;
    Receiver::Install.staged(&sender, &destination).await;
    let finished_context = Plan::at("commit finish", 0, Mode::Crash);
    assert!(
        stopped_at(&finished_context, Receiver::Install.activate(&destination))
            .await
            .is_none()
    );

    let before = image(&destination, Some(&progress(&request)));
    before_ready.release.send(()).unwrap();
    let refusal = mover.await.unwrap().unwrap_err();
    assert!(refusal.starts_with("chat_held:"), "{refusal}");
    assert_eq!(before, image(&destination, None));
    Receiver::Install.activate(&destination).await.unwrap();
    assert_eq!(sender.fingerprint(LOCAL), destination.fingerprint(LOCAL));
}

fn assert_activate_retries(error: &ErrorBody) {
    use cortexkit_role_agent_data::errors::{
        driver_action_for, may_refuse, Detail, DriverAction, RefusalCode,
    };
    use cortexkit_role_agent_data::Op;

    let wire = serde_json::to_vec(error).unwrap();
    let decoded: ErrorBody = serde_json::from_slice(&wire).unwrap();
    assert_eq!(decoded.code, RefusalCode::Busy, "{decoded:?}");
    assert!(may_refuse(Op::Activate, &decoded.code));
    assert_eq!(
        driver_action_for(Op::Activate, &decoded.code),
        DriverAction::RetryLater
    );
    assert!(matches!(
        decoded.typed_detail().unwrap(),
        Some(Detail::Busy(_))
    ));
    let detail = decoded.detail.unwrap();
    assert_eq!(detail["refs"][0]["reason_code"], "chat_held");
    assert_eq!(detail["refs"][0]["ref"], LOCAL);
    assert_eq!(decoded.message, "This chat is being moved to another harness on this computer; the install continues when the move has finished.");
}

fn saved_reply(machine: &Machine, session: &SessionRef) -> Option<String> {
    Store::open_for_move(&machine.db.with_file_name("sessions.db"))
        .unwrap()
        .load(session)
        .and_then(|state| state.move_reply)
        .map(|receipt| receipt.reply)
}

async fn mover_holds_first(receiver: Receiver, touches_source: bool) {
    let (sender, destination) = machines(&[LOCAL]);
    let request = request(touches_source);
    let remote_key = key(LOCAL);
    let undo = crate::agent_data::receiver::undo_file(
        &destination.db,
        receiver.cut(),
        &source::session_ref(&remote_key),
    );
    if touches_source {
        // This is the old runner's state. Activate prepares an undo image
        // before it tries to take the claim, even with no context rows yet.
        Store::open(&destination.db.with_file_name("sessions.db"))
            .unwrap()
            .save(&remote_key, &crate::store::Durable::default())
            .unwrap();
    }
    let (mut saved, pause) = boundary();
    let (mut before_move, mut mover) = moving(&destination, touches_source, Some(pause));
    at_move_boundary(&mut before_move.reached, &mut mover).await;
    receiver.staged(&sender, &destination).await;
    let claiming = Plan::at("activate before claim", 0, Mode::Pause);
    let activation = crate::agent_data::receiver::BEFORE_INSTALL_CLAIM
        .scope(Arc::clone(&claiming), receiver.activate(&destination));
    tokio::pin!(activation);
    tokio::select! {
        () = claiming.reached() => {},
        result = &mut activation => panic!("the install ended before its claim check: {result:?}"),
    }
    assert_eq!(undo.exists(), touches_source);
    before_move.release.send(()).unwrap();
    at_move_boundary(&mut saved.reached, &mut mover).await;
    let before = image(&destination, None);
    let receipt = saved_reply(&destination, &request.session).unwrap();
    claiming.go_on();
    let refused = activation.await;
    let after = image(&destination, None);
    let after_receipt = saved_reply(&destination, &request.session);
    saved.release.send(()).unwrap();
    let moved = mover.await.unwrap();

    assert_activate_retries(&refused.unwrap_err());
    assert!(
        !undo.exists(),
        "a refused claim left its private undo image"
    );
    assert_eq!(
        before, after,
        "the refused claim changed a store or the journal"
    );
    assert_eq!(after_receipt.as_deref(), Some(receipt.as_str()));
    assert_eq!(
        destination.moving(LOCAL),
        Some((receiver.cut().into(), MovingState::Staged))
    );
    assert_eq!(destination.status(receiver.cut()).await, "imported");
    moved.unwrap();
    receiver.activate(&destination).await.unwrap();
    assert_eq!(sender.fingerprint(LOCAL), destination.fingerprint(LOCAL));
    if !touches_source {
        assert_eq!(saved_reply(&destination, &request.session), None);
        let retry = run(&destination.db, &request).unwrap_err();
        assert!(retry.starts_with("session_already_moved:"), "{retry}");
    }
}

#[tokio::test]
async fn install_gets_retryable_busy_without_clearing_the_reply_until_the_move_finishes() {
    mover_holds_first(Receiver::Install, false).await;
}

#[tokio::test]
async fn restore_gets_retryable_busy_until_a_move_of_its_source_finishes() {
    mover_holds_first(Receiver::Restore, true).await;
}

#[tokio::test]
async fn activating_cut_gets_retryable_busy_and_the_same_command_can_finish_first() {
    let (sender, destination) = machines(&[LOCAL]);
    let request = request(false);
    let (mut before, mut mover) = moving(
        &destination,
        false,
        Some(|| {
            // The next point commits the final fence. Stop before it so the
            // resumed command has to finish a real, durable move.
            panic!("cut the move off after saving its destination state");
        }),
    );
    at_move_boundary(&mut before.reached, &mut mover).await;
    Receiver::Install.staged(&sender, &destination).await;
    let activating = Plan::at("activate installing", 0, Mode::Crash);
    assert!(
        stopped_at(&activating, Receiver::Install.activate(&destination))
            .await
            .is_none()
    );
    let install_key = crate::agent_data::install::key(CUT, HARNESS, LOCAL);
    // Older builds let a staged local move cross the install's claim. Build
    // that state with today's real mover, omitting only the claim it reads.
    crate::retire::rows::unname_plan(&destination.conn(), &[LOCAL.into()], &install_key).unwrap();
    before.release.send(()).unwrap();
    assert!(mover.await.unwrap_err().is_panic());
    crate::retire::rows::name_plan(&destination.conn(), &[LOCAL.into()], &install_key).unwrap();

    let held = image(&destination, None);
    assert_activate_retries(&Receiver::Install.activate(&destination).await.unwrap_err());
    assert_eq!(destination.status(CUT).await, "imported");
    destination
        .module
        .inner
        .agent_data
        .recover(&destination.module)
        .await;
    assert_eq!(image(&destination, None), held);
    assert_eq!(
        destination.moving(LOCAL),
        Some((CUT.into(), MovingState::Activating))
    );
    run(&destination.db, &request).unwrap();
    destination
        .module
        .inner
        .agent_data
        .recover(&destination.module)
        .await;
    assert_eq!(destination.moving(LOCAL), None);
    assert_eq!(sender.fingerprint(LOCAL), destination.fingerprint(LOCAL));
    assert!(saved_reply(&destination, &request.session).is_none());

    let (quiet_sender, quiet) = machines(&[LOCAL]);
    Receiver::Install.staged(&quiet_sender, &quiet).await;
    let quiet_reply = Receiver::Install.activate(&quiet).await.unwrap();
    let retry_reply = Receiver::Install.activate(&destination).await.unwrap();
    assert_eq!(retry_reply, quiet_reply);
    assert_eq!(destination.fingerprint(LOCAL), quiet.fingerprint(LOCAL));
}

async fn stage_empty_install(sender: &Machine, destination: &Machine) {
    sender.send_out(CUT, &[LOCAL]).await;
    destination.op("import", CUT, &[LOCAL]).await.unwrap();
    sender.release(CUT, &[LOCAL], "machine-b").await;
}

#[tokio::test]
async fn recovery_after_chat_completion_does_not_clear_a_later_moves_reply() {
    let (sender, destination) = machines(&[LOCAL]);
    let request = request(false);
    destination
        .conn()
        .execute_batch(
            "INSERT INTO notes(session_id,harness,content,created_at,updated_at)
         VALUES ('local-move','opencode2','note from the local move',1,1);",
        )
        .unwrap();
    let (mut before_ready, mut mover) = moving(&destination, false, None::<fn()>);
    at_move_boundary(&mut before_ready.reached, &mut mover).await;
    stage_empty_install(&sender, &destination).await;
    let finished_chat = Plan::at("activate facts released", 0, Mode::Crash);
    assert!(
        stopped_at(&finished_chat, Receiver::Install.activate(&destination))
            .await
            .is_none()
    );
    assert_eq!(
        destination.moving(LOCAL),
        Some((CUT.into(), MovingState::Activating))
    );
    assert!(
        crate::retire::rows::unfinished_plans(&destination.conn(), LOCAL)
            .unwrap()
            .is_empty()
    );
    before_ready.release.send(()).unwrap();
    let moved = mover.await.unwrap().unwrap();
    let saved = saved_reply(&destination, &request.session).unwrap();
    let states = |machine: &Machine| {
        dump(&Connection::open(machine.db.with_file_name("sessions.db")).unwrap())
    };
    let before_state = states(&destination);
    let fingerprint = destination.fingerprint(LOCAL);
    assert!(fingerprint.rows > 0);

    let destination = destination.restart().await;
    assert_eq!(destination.status(CUT).await, "activated");
    assert_eq!(destination.fingerprint(LOCAL), fingerprint);
    assert_eq!(states(&destination), before_state);
    assert_eq!(
        saved_reply(&destination, &request.session).as_deref(),
        Some(saved.as_str())
    );
    let retry = run(&destination.db, &request).unwrap();
    assert_eq!(
        serde_json::to_vec(&retry).unwrap(),
        serde_json::to_vec(&moved).unwrap()
    );
}

#[tokio::test]
async fn crashes_on_either_side_of_chat_completion_match_an_uninterrupted_install() {
    let (sender, destination) = machines(&[LOCAL]);
    destination.conn().execute_batch(
        "CREATE TRIGGER fixture_generation AFTER INSERT ON compartment_history_versions BEGIN
             UPDATE compartment_history_versions SET generation='fixture-generation' WHERE session_id=NEW.session_id;
         END;",
    ).unwrap();
    Store::open(&destination.db.with_file_name("sessions.db"))
        .unwrap()
        .save(
            &key(LOCAL),
            &crate::store::Durable {
                version: 42,
                ..Default::default()
            },
        )
        .unwrap();
    Receiver::Install.staged(&sender, &destination).await;
    let staged = destination.into_image().await;
    let quiet = staged.machine();
    let quiet_reply = Receiver::Install.activate(&quiet).await.unwrap();
    let plan_key = crate::agent_data::install::key(CUT, HARNESS, LOCAL);
    for (phase, held) in [
        ("activate state cleared", true),
        ("activate facts released", false),
    ] {
        let destination = staged.machine();
        let plan = Plan::at(phase, 0, Mode::Crash);
        assert!(stopped_at(&plan, Receiver::Install.activate(&destination))
            .await
            .is_none());
        assert_eq!(
            crate::retire::rows::unfinished_plans(&destination.conn(), LOCAL)
                .unwrap()
                .contains(&plan_key),
            held
        );
        assert!(
            !Store::open_for_move(&destination.db.with_file_name("sessions.db"))
                .unwrap()
                .has_rows(&key(LOCAL))
                .unwrap()
        );
        let destination = destination.restart().await;
        assert_eq!(
            Receiver::Install.activate(&destination).await.unwrap(),
            quiet_reply
        );
        assert_eq!(image(&destination, None), image(&quiet, None));
    }
}

async fn switch_call(
    machine: &Machine,
    method: &str,
    params: &Value,
) -> Result<Value, cortexkit_role_compaction::wire::Refusal> {
    let body = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
    crate::harness_switch::handle(&machine.module, &body).await
}

fn switch_list(machine: &Machine) -> Value {
    let from = SessionRef::new("other-runner", "opencode2", "local-move");
    Store::open(&machine.db.with_file_name("sessions.db"))
        .unwrap()
        .save(&from, &crate::store::Durable::default())
        .unwrap();
    let list = serde_json::to_vec(&list(false)).unwrap();
    let params = json!({
        "switch_id": "test-switch", "source": from, "destination": key(LOCAL),
        "list": {"id": "test-list", "bytes": list.len(), "sha256": sha256(&list),
                 "messages": 1, "served_by": "source"},
    });
    *machine.shared.local_move_list.lock().unwrap() = Some(list);
    params
}

#[tokio::test]
async fn a_service_move_survives_restart_and_refuses_an_install_claim() {
    let (sender, destination) = machines(&[LOCAL]);
    let params = switch_list(&destination);
    assert_eq!(
        switch_call(&destination, "move.check", &params)
            .await
            .unwrap()["ok"],
        true
    );
    let state_writer = Connection::open(destination.db.with_file_name("sessions.db")).unwrap();
    // Fail the destination save after the context transaction, without
    // waiting for SQLite's busy timeout or the service's answer window.
    state_writer
        .execute_batch(
            "CREATE TRIGGER stop_destination_save BEFORE INSERT ON sessions WHEN NEW.session = 's1'
         BEGIN SELECT RAISE(FAIL, 'stop after the moving fences'); END;",
        )
        .unwrap();
    let stopped = switch_call(&destination, "move.run", &params)
        .await
        .unwrap_err();
    assert_eq!(stopped.code, "move_incomplete", "{stopped:?}");
    state_writer
        .execute_batch("DROP TRIGGER stop_destination_save")
        .unwrap();
    drop(state_writer);
    seed(&sender.conn(), LOCAL, PROJECT);
    sender.send_out(CUT, &[LOCAL]).await;
    let destination = destination.into_image().await.machine();
    let before = image(&destination, None);

    let refused =
        crate::agent_data::install::claim(&mut destination.conn(), CUT, &[key(LOCAL)]).unwrap();
    assert!(matches!(
        refused,
        Some(crate::agent_data::install::ClaimRefusal::Mover(_))
    ));
    let refused = destination.op("import", CUT, &[LOCAL]).await.unwrap_err();
    assert_eq!(code(&refused), "busy");
    assert!(
        refused.message.contains("being moved to another harness"),
        "{refused:?}"
    );
    assert_eq!(before, image(&destination, None));

    switch_call(&destination, "move.run", &params)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_claim_under_another_harness_does_not_hold_the_name() {
    let (_, machine) = machines(&[LOCAL]);
    let request = request(false);
    let other = crate::agent_data::install::key(CUT, "claude-code", LOCAL);
    crate::retire::rows::name_plan(&machine.conn(), &[LOCAL.into()], &other).unwrap();
    run(&machine.db, &request).unwrap();
    assert_eq!(
        crate::retire::rows::unfinished_plans(&machine.conn(), LOCAL).unwrap(),
        vec![other]
    );
}

#[tokio::test]
async fn an_install_claim_survives_restart_and_a_new_service_move_must_wait() {
    let (sender, destination) = machines(&[LOCAL]);
    let params = switch_list(&destination);
    Receiver::Install.staged(&sender, &destination).await;
    let claimed = Plan::at("activate claimed", 0, Mode::Crash);
    assert!(
        stopped_at(&claimed, Receiver::Install.activate(&destination))
            .await
            .is_none()
    );
    let destination = destination.into_image().await.machine();
    let before = image(&destination, None);
    let refused = switch_call(&destination, "move.run", &params)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "chat_held", "{refused:?}");
    assert_eq!(image(&destination, None), before);
    Receiver::Install.activate(&destination).await.unwrap();
}

#[tokio::test]
async fn quiet_move_and_install_claim_use_only_keyed_hold_reads() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    fn trace(conn: &mut Connection) -> Arc<Mutex<Vec<Vec<String>>>> {
        let chunks = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let output = Arc::clone(&chunks);
        let current = Mutex::new(None::<Vec<String>>);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |event: TraceEvent<'_>| {
                let TraceEvent::Stmt(stmt, fallback) = event else {
                    return;
                };
                if fallback.starts_with("--") {
                    return;
                }
                let sql = stmt.expanded_sql().unwrap_or_else(|| fallback.to_owned());
                let mut current = current.lock().unwrap();
                if sql.starts_with("BEGIN IMMEDIATE") {
                    *current = Some(Vec::new());
                } else if sql == "COMMIT" {
                    if let Some(statements) = current.take() {
                        output.lock().unwrap().push(statements);
                    }
                } else if let Some(statements) = current.as_mut() {
                    statements.push(sql);
                }
            }),
        )
        .unwrap();
        chunks
    }

    let (_, machine) = machines(&[LOCAL]);
    let request = request(false);
    let db = ContextDb::open_for_move(&machine.db).unwrap();
    let move_trace = db.with_connection(trace);
    let store = Store::open_for_move(&machine.db.with_file_name("sessions.db")).unwrap();
    move_in::move_in(db, &store, &Settings::default().into(), &request).unwrap();
    let transactions = move_trace.lock().unwrap();
    let ready = transactions
        .iter()
        .find(|tx| {
            tx.iter().any(|sql| {
                sql.starts_with("INSERT OR REPLACE INTO schema_migrations_meta")
                    && sql.contains("\"state\":\"moving\"")
            })
        })
        .unwrap();
    let first_fence = ready
        .iter()
        .position(|sql| sql.contains("\"state\":\"moving\""))
        .unwrap();
    let ready_reads = ready[..first_fence]
        .iter()
        .filter(|sql| {
            sql.contains("WHERE key = 'retire_plan:")
                && sql.trim_start().starts_with("SELECT value")
        })
        .count();
    assert_eq!(ready_reads, 2, "{ready:?}");

    // The finished fence is deliberately still present: it is not a hold.
    let mut conn = machine.conn();
    let install_trace = trace(&mut conn);
    assert!(
        crate::agent_data::install::claim(&mut conn, CUT, &[key(LOCAL)])
            .unwrap()
            .is_none()
    );
    let claim = &install_trace.lock().unwrap()[0];
    let claim_reads = claim
        .iter()
        .filter(|sql| {
            sql.starts_with("SELECT key, value FROM schema_migrations_meta WHERE key = '")
                && sql.contains("WHERE idx.key = 'retire_plan:s1'")
        })
        .count();
    assert_eq!(claim_reads, 1, "{claim:?}");
    eprintln!("hold reads: stage/ready {ready_reads} ({} total statements), install/claim {claim_reads} ({} total statements)", ready.len(), claim.len());
}
