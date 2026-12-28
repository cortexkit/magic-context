//! `wrapup.start`, `summarizer.read` and `summarizer.watch` through the
//! service, on a chat with history and a summarizer that a Setup made and a
//! restart left cold: its worker is gone, its saved state remains. The
//! runner answers the bring-up's two reads (`session.entries` and
//! `session.applied_view`) the ordinary way, or refuses them as Thalamus
//! and Model Runner refuse them.

use super::*;
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Cursor, Entry, Head, Role};

pub(super) fn wrapup_params(switch_id: &str) -> Value {
    json!({
        "switch_id": switch_id,
        "chat": {"harness": "opencode2", "session": "oc-synthetic", "runner": "thalamus"},
    })
}

pub(super) fn chat_params() -> Value {
    json!({"chat": {"harness": "opencode2", "session": "oc-synthetic", "runner": "thalamus"}})
}

/// `messages` messages of 400 characters, a person's at 1, 5 and 23 and
/// the assistant's otherwise, served whole.
pub(super) fn transcript(messages: u64) -> ReadPage {
    transcript_named(messages, "m")
}

/// The same, with message ids `<prefix><ordinal>`.
pub(super) fn transcript_named(messages: u64, prefix: &str) -> ReadPage {
    let entries: Vec<Entry> = (1..=messages)
        .map(|ordinal| {
            Entry::new(
                ordinal,
                format!("{prefix}{ordinal}"),
                if [1, 5, 23].contains(&ordinal) {
                    Role::User
                } else {
                    Role::Assistant
                },
                ordinal,
                vec![Part::new(
                    "p",
                    PartBody::Text {
                        text: "a".repeat(400).into(),
                    },
                )],
            )
        })
        .collect();
    let mut head = Head::new();
    head.newest = entries
        .last()
        .map(|entry| Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone()));
    ReadPage::new(entries, head)
}

/// A Setup of the old chat over `page` (with `setup`) in one module, then
/// a module restart: the chat is cold, with saved state and an applied view
/// ck-mc does not know since the restart. The runner applies the last view
/// the worker offered.
pub(super) async fn cold_chat_with(
    page: ReadPage,
    setup: cortexkit_role_compaction::setup::SetupRequest,
) -> Fixture {
    let mut fixture = setup_chat_with(page, setup).await;
    fixture.restart();
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    fixture
}

/// Setup reads and saves on real threads. A paused clock would jump to the
/// end of a quiet chat meanwhile, and the chat's worker would be gone.
async fn setup_chat_with(
    page: ReadPage,
    setup: cortexkit_role_compaction::setup::SetupRequest,
) -> Fixture {
    crate::embedding::circuit_tests::without_auto_advance(
        "the chat's Setup",
        set_up_chat(page, setup),
    )
    .await
}

async fn set_up_chat(
    page: ReadPage,
    mut setup: cortexkit_role_compaction::setup::SetupRequest,
) -> Fixture {
    let fixture = Fixture::with_summary(false);
    *fixture.lists.transcript.lock().unwrap() = Some(page);
    setup.statement_epoch = Some("epoch".into());
    setup.statement_seq = Some(1);
    let mut conditions = cortexkit_role_compaction::notice::Conditions::new(
        setup.model.clone(),
        setup.context_window,
        setup.output_reserve,
        setup.rules.clone(),
    );
    conditions.accepts_images = setup.accepts_images;
    conditions.signed_floor = setup.signed_floor.clone();
    conditions.statement_epoch = Some("epoch".into());
    let mut route = route(source());
    route.workdir = Some(fixture.dir.path().display().to_string());
    fixture
        .module
        .setup(route, setup)
        .unwrap_or_else(|error| panic!("the Setup was refused: {error:?}"));
    fixture.module.idle(&source()).await.unwrap();
    // The runner reports the view it was offered as applied, in a notice,
    // until the worker offers nothing new: then ck-mc saved no view that
    // is still unconfirmed, and after a restart it knows none (it reads
    // the applied view back).
    for seq in 2..6 {
        let offered = fixture.lists.offered.lock().unwrap().len();
        let applied = fixture.lists.offered.lock().unwrap().last().cloned();
        assert!(applied.is_some(), "the Setup offered no view");
        *fixture.lists.applied.lock().unwrap() = applied.clone();
        let mut conditions = conditions.clone();
        conditions.statement_seq = Some(seq);
        let mut notice = cortexkit_role_compaction::notice::NoticeRequest::new(1, conditions);
        notice.applied_view = applied
            .as_ref()
            .map(cortexkit_role_compaction::view::View::applied);
        fixture.module.notice(&source(), notice).unwrap();
        fixture.module.idle(&source()).await.unwrap();
        if fixture.lists.offered.lock().unwrap().len() == offered {
            break;
        }
    }
    fixture
}

pub(super) async fn cold_chat() -> Fixture {
    cold_chat_with(transcript(24), setup_request()).await
}

/// Await this request's answer even if the service's reply window closes.
pub(super) async fn settle_wrapup(fixture: &Fixture, switch_id: &str) -> Result<Value, Refusal> {
    fixture
        .settle(WRAPUP_START, &wrapup_params(switch_id))
        .await
}

fn scheduled() -> Value {
    json!({"outcome": "scheduled", "total_messages": 24})
}

async fn assert_cold_child_scope(fixture: &Fixture) {
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
    let (report, scope) = tokio::sync::oneshot::channel();
    *fixture.lists.child_scope.lock().unwrap() = Some(report);
    assert_eq!(settle_wrapup(fixture, "w1").await, Ok(scheduled()));
    let folder = tokio::time::timeout(std::time::Duration::from_secs(5), scope)
        .await
        .expect("the summary never tried to send to its child")
        .unwrap()
        .expect("the summary child needs its own chat's folder");
    assert_eq!(folder, fixture.dir.path().display().to_string());
}

#[tokio::test]
async fn cold_wrapup_after_quiet_expiry_sends_the_child_its_setup_folder() {
    use std::time::Duration;
    let _serial = SERIAL.lock().await;
    let fixture = setup_chat_with(transcript(24), setup_request()).await;
    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(10 * 60 + 1)).await;
    assert!(fixture.module.worker_is_quiet(&source()));
    fixture.module.spawn_quiet_carry_sweep();
    tokio::time::sleep(Duration::from_secs(2 * 60 * 60)).await;
    tokio::time::resume();
    assert_cold_child_scope(&fixture).await;
}

#[tokio::test]
async fn cold_wrapup_after_restart_sends_the_child_its_setup_folder() {
    let _serial = SERIAL.lock().await;
    assert_cold_child_scope(&cold_chat().await).await;
}

#[tokio::test]
async fn cold_wrapup_of_an_older_chat_without_a_saved_folder_needs_one_turn() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let store = crate::store::Store::open(&fixture.path("sessions.db")).unwrap();
    let mut saved = store.load(&source()).unwrap();
    saved.setup_scope = None;
    store.save(&source(), &saved).unwrap();
    let refusal = settle_wrapup(&fixture, "w1").await.unwrap_err();
    assert_eq!(refusal.code, wrapup::NOT_READY);
    assert_eq!(
        refusal.message,
        "This chat needs one turn before its history can be summarized."
    );
    assert_eq!(
        refusal.detail,
        Some(json!({"retry": false, "cause": "missing_project_folder"}))
    );
    assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 0);
    assert!(store.load(&source()).unwrap().wrapup_target.is_none());
}

fn runner_refusal(code: &str, message: &str, detail: Option<Value>) -> ClientError {
    let mut error = ClientError::refused(code, message);
    error.detail = detail;
    error
}

/// A cold chat with unsummarized history: the bring-up reads the transcript
/// and, once, the applied view, adopts it, and the wrap-up is accepted. No
/// view is offered. The identical call answers the same and reads nothing;
/// a call under another switch id finds the same target saved and answers
/// the same total.
#[tokio::test]
async fn a_cold_chat_is_brought_up_by_reads_and_scheduled_and_a_repeat_answers_the_same() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let offered = fixture.lists.offered.lock().unwrap().len();
    assert_eq!(settle_wrapup(&fixture, "w1").await, Ok(scheduled()));
    assert!(fixture.lists.reads.load(Ordering::SeqCst) >= 1);
    assert_eq!(fixture.lists.applied_reads.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.lists.offered.lock().unwrap().len(), offered);
    let target = crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .load(&source())
        .unwrap()
        .wrapup_target;
    assert!(target.is_some());

    let reads = fixture.lists.reads.load(Ordering::SeqCst);
    assert_eq!(settle_wrapup(&fixture, "w1").await, Ok(scheduled()));
    assert_eq!(fixture.lists.reads.load(Ordering::SeqCst), reads);
    // The service remembers the answer for its switch id: another request
    // under it is a conflict.
    let mut other = wrapup_params("w1");
    other["chat"]["session"] = "oc-other".into();
    assert_eq!(
        fixture
            .call(WRAPUP_START, &other)
            .await
            .map_err(|refusal| refusal.code),
        Err(REQUEST_CONFLICT.to_owned())
    );
    assert_eq!(settle_wrapup(&fixture, "w2").await, Ok(scheduled()));
    let kept = crate::store::Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .load(&source())
        .unwrap()
        .wrapup_target;
    assert_eq!(kept, target);
}

/// A runner that refuses this module as the chat's summarizer
/// (`compaction_not_permitted`, Model Runner's three reasons) on either read
/// of the bring-up: `summarizer_off` with the cause and the runner's reason,
/// whichever read it refused.
#[tokio::test]
async fn a_runner_refusing_the_summarizer_answers_summarizer_off_with_its_reason() {
    let _serial = SERIAL.lock().await;
    for read in ["session.entries", "session.applied_view"] {
        for reason in [
            "session_not_held",
            "no_compaction_item",
            "provider_mismatch",
        ] {
            let fixture = cold_chat().await;
            let refusal = runner_refusal(
                "compaction_not_permitted",
                "the caller is not this session's compaction provider",
                Some(json!({"reason": reason})),
            );
            match read {
                "session.entries" => fixture
                    .lists
                    .read_answers
                    .lock()
                    .unwrap()
                    .push_back(Err(refusal)),
                _ => *fixture.lists.applied_refusal.lock().unwrap() = Some(refusal),
            }
            let answer = fixture
                .outcome(WRAPUP_START, &wrapup_params("w1"))
                .await
                .unwrap_err();
            assert_eq!(answer.code, wrapup::SUMMARIZER_OFF, "{read} {reason}");
            assert_eq!(
                answer.detail,
                Some(json!({"cause": "runner_refused", "reason": reason})),
                "{read} {reason}"
            );
        }
    }
}

/// Any other failure of either read (`internal_error`, a transport failure)
/// is `not_ready` with `retry: true`; the chat is not suspended, and the
/// next call reads again and schedules.
#[tokio::test]
async fn another_failed_read_answers_not_ready_and_the_next_call_reads_again() {
    let _serial = SERIAL.lock().await;
    let failures = [
        (
            "session.entries",
            runner_refusal("internal_error", "boom", None),
        ),
        ("session.entries", ClientError::new("connection lost")),
        (
            "session.applied_view",
            runner_refusal("internal_error", "boom", None),
        ),
        ("session.applied_view", ClientError::new("connection lost")),
    ];
    for (read, error) in failures {
        let fixture = cold_chat().await;
        match read {
            "session.entries" => fixture
                .lists
                .read_answers
                .lock()
                .unwrap()
                .push_back(Err(error.clone())),
            _ => *fixture.lists.applied_refusal.lock().unwrap() = Some(error.clone()),
        }
        let answer = settle_wrapup(&fixture, "w1").await.unwrap_err();
        assert_eq!(answer.code, wrapup::NOT_READY, "{read} {error:?}");
        assert_eq!(
            answer.detail,
            Some(json!({"retry": true})),
            "{read} {error:?}"
        );
        *fixture.lists.applied_refusal.lock().unwrap() = None;
        assert_eq!(
            settle_wrapup(&fixture, "w1").await,
            Ok(scheduled()),
            "{read} {error:?}"
        );
    }
}

/// Thalamus on OpenCode 2 with the OpenCode server stopped: the first page
/// of the transcript is served from memory, a later one is refused whole
/// (`transient` with `content_unreadable:`; the same for
/// `served_bytes_changed`). The answer is `not_ready` with `retry: true`;
/// nothing of the partial read is adopted or saved (no applied-view read,
/// the stores unchanged), the chat is not suspended, and the next call reads
/// again from the start and schedules.
#[tokio::test]
async fn a_transcript_refused_after_its_first_page_answers_not_ready_and_is_read_again() {
    let _serial = SERIAL.lock().await;
    for (code, message) in [
        (
            "transient",
            "content_unreadable: the OpenCode server did not answer",
        ),
        ("served_bytes_changed", "served bytes changed"),
    ] {
        let fixture = cold_chat().await;
        let mut first = transcript(24);
        first.entries.truncate(12);
        first.next_after = Some(12);
        fixture
            .lists
            .read_answers
            .lock()
            .unwrap()
            .extend([Ok(first), Err(runner_refusal(code, message, None))]);
        let before = fixture.dump();
        let failed_from = fixture.lists.read_requests.lock().unwrap().len();
        let answer = fixture
            .outcome(WRAPUP_START, &wrapup_params("w1"))
            .await
            .unwrap_err();
        assert_eq!(answer.code, wrapup::NOT_READY, "{code}");
        assert_eq!(answer.detail, Some(json!({"retry": true})), "{code}");
        assert_eq!(
            fixture.lists.applied_reads.load(Ordering::SeqCst),
            0,
            "{code}"
        );
        let after = fixture.dump();
        // The chat's saved state is as it was. The apps' copy of the
        // transcript (the `app_read_*` tables) shows what the worker's index
        // holds after the failed read, marked not ready, as after any failed
        // read; the next read replaces it.
        let saved = |lines: &[String]| -> Vec<String> {
            lines
                .iter()
                .filter(|line| !line.starts_with("app_read_"))
                .cloned()
                .collect()
        };
        assert_eq!(
            saved(&after),
            saved(&before),
            "{code}: the partial read was saved"
        );
        let saved_state = crate::store::Store::open(&fixture.path("sessions.db"))
            .unwrap()
            .load(&source())
            .unwrap();
        assert!(saved_state.wrapup_target.is_none(), "{code}");
        let again_from = fixture.lists.read_requests.lock().unwrap().len();
        assert_eq!(
            again_from - failed_from,
            2,
            "{code}: one page, then the refusal"
        );
        assert_eq!(
            settle_wrapup(&fixture, "w1").await,
            Ok(scheduled()),
            "{code}"
        );
        let requests = fixture.lists.read_requests.lock().unwrap().clone();
        assert_eq!(
            format!("{:?}", requests[again_from].select),
            format!("{:?}", requests[failed_from].select),
            "{code}: the next call did not read again from the start"
        );
    }
}

/// While prefrontal's freeze holds a chat, both runners answer the two
/// reads exactly as for any idle chat: neither runner's hold or freeze
/// touches its read handlers (both owners read this from their code). So
/// the bring-up needs nothing but the ordinary answers, in each runner's
/// recorded form: Model Runner's transcript and applied view
/// (`testdata/plan-note-writer-1201/before/no-call`), and Thalamus's
/// transcript (`testdata/thalamus/omitted-parts-v1`) with the view the
/// worker offered. The
/// cold chat comes from the fixture's own Setup; after the restart the
/// runner answers with the recorded forms.
#[tokio::test]
async fn the_bring_up_needs_only_each_runners_ordinary_answers() {
    let _serial = SERIAL.lock().await;
    let broca = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/plan-note-writer-1201/before/no-call"
    );
    let read = |name: &str| std::fs::read(format!("{broca}/{name}.json")).unwrap();
    let broca_entries = crate::transport::decode_session_entries(
        "broca",
        &read("compaction.session.entries.compact"),
    )
    .unwrap();
    let broca_applied: AppliedViewAnswer =
        serde_json::from_slice(&read("compaction.session.applied_view.after")).unwrap();
    let thalamus_entries = crate::transport::decode_session_entries(
        "thalamus",
        include_bytes!("../../testdata/thalamus/omitted-parts-v1/entries.json"),
    )
    .unwrap();
    for (runner, entries, applied) in [
        ("model runner", broca_entries, Some(broca_applied)),
        ("thalamus", thalamus_entries, None),
    ] {
        let fixture = cold_chat().await;
        *fixture.lists.transcript.lock().unwrap() = Some(entries);
        if let Some(applied) = applied {
            *fixture.lists.applied.lock().unwrap() = applied.view;
        }
        let offered = fixture.lists.offered.lock().unwrap().len();
        let answer = settle_wrapup(&fixture, "w1").await;
        assert!(
            answer.as_ref().is_ok_and(|answer| matches!(
                answer["outcome"].as_str(),
                Some("scheduled" | "nothing_to_do")
            )),
            "{runner}: {answer:?}"
        );
        assert_eq!(
            fixture.lists.applied_reads.load(Ordering::SeqCst),
            1,
            "{runner}: the applied view was not read back"
        );
        assert_eq!(
            fixture.lists.offered.lock().unwrap().len(),
            offered,
            "{runner}"
        );
    }
}

/// `summarizer.read` answers exactly the apps' `summarizer` section of the
/// chat, and a chat a move holds gets the gate's refusal, as the apps do.
#[tokio::test]
async fn summarizer_read_is_the_apps_section_and_a_held_chat_gets_the_gates_refusal() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    assert_eq!(settle_wrapup(&fixture, "w1").await, Ok(scheduled()));
    let apps = |fixture: &Fixture| {
        let module = fixture.module.clone();
        async move {
            module
                .app_request(
                    "session_data.read",
                    json!({"session": source(), "section": "summarizer"}),
                )
                .await
        }
    };
    let read = fixture.call(SUMMARIZER_READ, &chat_params()).await;
    assert!(read.is_ok(), "{read:?}");
    // Once the accepted wrap-up's first run has ended (the test runner gives
    // it no model), nothing changes the object between two reads. The app
    // reader's clock is frozen for both, so the envelope's time is compared
    // too.
    fixture.module.idle(&source()).await.unwrap();
    let app_read = fixture.module.app_read();
    app_read.freeze_clock(Some(crate::app_read::now_ms())).await;
    let read = fixture.call(SUMMARIZER_READ, &chat_params()).await;
    assert!(read.is_ok(), "{read:?}");
    assert_eq!(read, apps(&fixture).await);
    app_read.freeze_clock(None).await;

    let _hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    let refused = fixture.call(SUMMARIZER_READ, &chat_params()).await;
    assert_eq!(
        refused.as_ref().map_err(|refusal| refusal.code.as_str()),
        Err(crate::agent_data::SESSION_MOVING)
    );
    assert_eq!(refused, apps(&fixture).await);
}

/// The watch hints once per change of the `summarizer` object or of the
/// gate's answer for the name, and never for a change of the chat's other
/// rows; it ends when the route is gone (`emit` answers false) or when the
/// apps' watch ends.
#[tokio::test]
async fn the_watch_hints_once_per_change_of_the_summarizer_object() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let chat = Chat {
        harness: "opencode2".into(),
        session: "oc-synthetic".into(),
        runner: "thalamus".into(),
    };
    let (notices, subscription) = crate::app_read::Subscription::for_tests();
    let (hints, mut hinted) = tokio::sync::mpsc::unbounded_channel();
    let route_open = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let open = Arc::clone(&route_open);
    let module = fixture.module.clone();
    let watched = chat.clone();
    let watching = tokio::spawn(async move {
        watch_loop(&module, &watched, subscription, move |bytes| {
            let open = open.load(Ordering::SeqCst);
            let _ = hints.send(bytes);
            async move { open }
        })
        .await;
    });
    let notice = || json!({"schema": 1, "op": "context.watch", "kind": "changes"});
    // Wait until the loop has fully handled a notice: it takes the next one
    // only after the one before, so once both of two sent notices are
    // taken, the first is done (and any hint it causes is sent).
    async fn handled(notices: &tokio::sync::mpsc::Sender<Value>, notice: Value) {
        notices.send(notice.clone()).await.unwrap();
        notices.send(notice).await.unwrap();
        while notices.capacity() < notices.max_capacity() {
            tokio::task::yield_now().await;
        }
    }

    // A row change that leaves the object as it was: no hint.
    handled(&notices, notice()).await;
    assert!(hinted.try_recv().is_err());

    // The wrap-up is accepted (and its summary run, which the test runner
    // refuses, ends): the object changed, so a hint naming the chat comes.
    assert_eq!(settle_wrapup(&fixture, "w1").await, Ok(scheduled()));
    fixture.module.idle(&source()).await.unwrap();
    let mut changed = false;
    for _ in 0..1000 {
        handled(&notices, notice()).await;
        if let Ok(hint) = hinted.try_recv() {
            assert_eq!(hint, hint_bytes(&chat));
            changed = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(changed, "no hint for the accepted wrap-up");
    // Once the object stays as it is, row changes bring no hint.
    handled(&notices, notice()).await;
    while hinted.try_recv().is_ok() {}
    handled(&notices, notice()).await;
    assert!(hinted.try_recv().is_err(), "a hint without a change");

    // A move takes the chat: the gate's answer changes, one hint.
    let hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    handled(&notices, notice()).await;
    assert_eq!(hinted.try_recv().ok(), Some(hint_bytes(&chat)));
    handled(&notices, notice()).await;
    assert!(hinted.try_recv().is_err());

    // The route is gone: the next hint is the last thing the loop does. The
    // hold let go is itself a change the loop hears from the gate, so it may
    // have ended before the notice is sent.
    route_open.store(false, Ordering::SeqCst);
    drop(hold);
    let _ = notices.send(notice()).await;
    watching.await.unwrap();
    assert!(hinted.try_recv().is_ok());

    // The apps' watch ends: so does the loop.
    let (notices, subscription) = crate::app_read::Subscription::for_tests();
    drop(notices);
    watch_loop(&fixture.module, &chat, subscription, |_| async { true }).await;
}
