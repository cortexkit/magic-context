//! Guards of `wrapup.start` that the service's ordinary tests do not decide
//! alone: each test here fails when its guard is removed.

use super::wrapup_service_tests::{
    cold_chat, cold_chat_with, settle_wrapup, transcript, wrapup_params,
};
use super::*;
use crate::session::wrapup_switch::SwitchWrapupAnswer;
use std::time::Duration;

/// The worker map's gate: a chat a move holds gets no worker, even when the
/// service's own checks are passed (here, by asking the module directly, as
/// a request does that arrives just before the hold is taken). The answer
/// is the gate's refusal, and no worker is made.
#[tokio::test]
async fn a_worker_is_not_made_for_a_chat_a_move_holds() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let _hold = fixture
        .module
        .journal()
        .hold_for_switch(
            &[("opencode2".to_owned(), "oc-synthetic".to_owned())],
            SwitchKind::Run,
            &destination(),
        )
        .unwrap();
    let answer = fixture.module.switch_wrapup(&source()).await.unwrap();
    assert!(
        matches!(&answer, SwitchWrapupAnswer::Gated(refusal) if refusal.code == crate::agent_data::SESSION_MOVING),
        "{answer:?}"
    );
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
}

/// A move journal that cannot be read may name any chat: `wrapup.start`
/// answers `chat_held`, exactly as `move.check` does, not the gate's
/// `session_moving`.
#[tokio::test]
async fn an_unreadable_move_journal_holds_the_chat_as_a_check_answers_it() {
    let _serial = SERIAL.lock().await;
    let mut fixture = Fixture::new();
    let journal = fixture.path("agent-data-journal.json");
    std::fs::write(&journal, b"{ not json").unwrap();
    fixture.module = Module::with_journal(
        Runner(Arc::clone(&fixture.lists)),
        crate::pass::Settings::default(),
        Some(crate::context_db::ContextDb::open(&fixture.path("context.db")).unwrap()),
        Some(crate::store::Store::open(&fixture.path("sessions.db")).unwrap()),
        Arc::new(crate::agent_data::Journal::load(journal)),
        false,
    );
    let check = fixture.call(MOVE_CHECK, &forward("s1")).await.unwrap_err();
    assert_eq!(check.code, CHAT_HELD, "{check:?}");
    let wrapup = fixture
        .call(WRAPUP_START, &wrapup_params("w1"))
        .await
        .unwrap_err();
    assert_eq!(wrapup.code, CHAT_HELD, "{wrapup:?}");
    assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
}

/// The service's own gate check answers a chat moved to another computer
/// (`session_moved`) even when this module keeps no saved state of it, as
/// after a release: without it the request would reach the worker map,
/// which holds nothing for the chat, and be answered `session_unknown`.
#[tokio::test]
async fn a_chat_moved_to_another_computer_is_answered_moved_without_saved_state() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::with_summary(false);
    fixture
        .module
        .journal()
        .change(|contents| {
            contents
                .session_mut("thalamus", "opencode2", "oc-synthetic")
                .released = Some(crate::agent_data::journal::Released {
                cut: "0123456789abcdef0123456789abcdef".into(),
                holder: "other-computer".into(),
                holder_box: None,
                archive: None,
            });
        })
        .unwrap();
    let refusal = fixture
        .call(WRAPUP_START, &wrapup_params("w1"))
        .await
        .unwrap_err();
    assert_eq!(
        refusal.code,
        crate::agent_data::SESSION_MOVED,
        "{refusal:?}"
    );
}

/// A chat whose worker is already up to date is not read again: a repeat
/// under another switch id answers from the worker without a transcript
/// or applied-view read.
#[tokio::test]
async fn a_repeat_on_a_chat_brought_up_already_reads_nothing() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat().await;
    let first = settle_wrapup(&fixture, "w1").await.unwrap();
    assert_eq!(first["outcome"], "scheduled", "{first}");
    fixture.module.idle(&source()).await.unwrap();
    let reads = fixture.lists.reads.load(Ordering::SeqCst);
    let applied = fixture.lists.applied_reads.load(Ordering::SeqCst);
    assert!(reads > 0, "the first call brought the chat up by reading");
    let again = settle_wrapup(&fixture, "w2").await.unwrap();
    assert_eq!(again, first);
    assert_eq!(fixture.lists.reads.load(Ordering::SeqCst), reads);
    assert_eq!(fixture.lists.applied_reads.load(Ordering::SeqCst), applied);
}

async fn wait_for_selects(fixture: &Fixture, count: usize) {
    // Only so that a missing summary ends the test: the other tests that run
    // beside it can take the processor for seconds.
    tokio::time::timeout(Duration::from_secs(60), async {
        while fixture.lists.selects.load(Ordering::SeqCst) < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the summary never asked for its model");
}

#[tokio::test]
async fn replay_starts_an_interrupted_wrapup_but_not_one_already_running() {
    let _serial = SERIAL.lock().await;
    let mut fixture = cold_chat().await;
    fixture.lists.selects_open.send_replace(false);
    let first = settle_wrapup(&fixture, "w1").await.unwrap();
    assert_eq!(first["outcome"], "scheduled");
    wait_for_selects(&fixture, 1).await;
    fixture.restart();
    // Exercise replay without the startup sweep, then use a new switch id
    // to send a second request to the worker while its first run is blocked.
    assert_eq!(settle_wrapup(&fixture, "w1").await.unwrap(), first);
    assert!(fixture.module.retry_test_barrier(&source()).await);
    wait_for_selects(&fixture, 2).await;
    assert_eq!(settle_wrapup(&fixture, "w2").await.unwrap(), first);
    assert!(fixture.module.retry_test_barrier(&source()).await);
    fixture.lists.selects_open.send_replace(true);
    fixture.module.idle(&source()).await.unwrap();
    assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn user_command_replay_resumes_its_saved_wrapup() {
    use cortexkit_role_user_commands as wire;

    let _serial = SERIAL.lock().await;
    let mut fixture = cold_chat().await;
    let key = source();
    let caller = subc_protocol::Principal::Reserved {
        module_id: "occipital".into(),
    };
    let request = wire::ModulePreviewRequest::new(
        "wrapup",
        wire::Subject::session(wire::SessionRef::new(
            &key.runner,
            &key.harness,
            &key.session,
        )),
        serde_json::from_value(json!({"messages_to_keep": 0})).unwrap(),
        wire::Caller::new("desktop", "operator_app"),
    );
    let preview =
        serde_json::to_vec(&json!({"method":"commands.preview", "params":request})).unwrap();
    let preview: wire::Preview = serde_json::from_value(
        fixture
            .module
            .command_request(&caller, &preview)
            .await
            .unwrap(),
    )
    .unwrap();
    let run = wire::ModuleRunRequest::new(request, preview.version, "replayed-wrapup");
    let run = serde_json::to_vec(&json!({"method":"commands.run", "params":run})).unwrap();

    fixture.lists.selects_open.send_replace(false);
    let first = fixture.module.command_request(&caller, &run).await.unwrap();
    assert_eq!(first["outcome"], "scheduled");
    wait_for_selects(&fixture, 1).await;
    fixture.restart();
    assert_eq!(
        fixture.module.command_request(&caller, &run).await.unwrap(),
        first
    );
    assert!(fixture.module.retry_test_barrier(&key).await);
    wait_for_selects(&fixture, 2).await;
    assert_eq!(
        fixture.module.command_request(&caller, &run).await.unwrap(),
        first
    );
    assert!(fixture.module.retry_test_barrier(&key).await);
    fixture.lists.selects_open.send_replace(true);
    fixture.module.idle(&key).await.unwrap();
    assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 2);
}

fn save_interrupted_wrapup(fixture: &Fixture, retry: Value) {
    use crate::app_read::summarizer::{Saved, Wrapup};
    use crate::session::wrapup::Target;

    crate::context_db::open_connection(&fixture.path("context.db"), Default::default())
        .unwrap()
        .execute_batch(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
             VALUES ('oc-synthetic','opencode2',1,1,181,'m1','m181','Summary','Content',1);",
        )
        .unwrap();
    let store = crate::store::Store::open(&fixture.path("sessions.db")).unwrap();
    let mut saved = store.load(&source()).unwrap();
    let mut progress = Wrapup::new(crate::summary::account_wait::now_ms(), 1, 316);
    progress.done_messages = 181;
    progress.runs_done = 1;
    saved.summarizer_status = Some(Saved {
        wrapup: Some(progress),
        ..Default::default()
    });
    saved.wrapup_target = Some(Target {
        until: 317,
        last_mid: "m316".into(),
        switch: false,
        host: false,
    });
    saved.wrapup_retry = Some(serde_json::from_value(retry).unwrap());
    store.save(&source(), &saved).unwrap();
}

#[tokio::test]
async fn startup_resumes_an_interrupted_wrapup_without_a_notice() {
    let _serial = SERIAL.lock().await;
    let mut fixture = cold_chat_with(transcript(316), setup_request()).await;
    save_interrupted_wrapup(
        &fixture,
        json!({"tries": 0, "next": null, "stopped": false}),
    );
    fixture.restart();
    fixture.lists.selects_open.send_replace(false);

    fixture.module.resume_saved_wrapups().await;
    assert!(fixture.module.retry_test_barrier(&source()).await);
    wait_for_selects(&fixture, 1).await;
    fixture.lists.selects_open.send_replace(true);
    fixture.module.idle(&source()).await.unwrap();
    assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 1);
}

/// After a restart no Setup comes for a quiet chat. The run that was in
/// flight may still end with an answer in the runner, so the module reads it
/// first, and compares it with the texts of the chat's own memory pack. Here
/// the runner no longer knows the run, so the wrap-up is sent again at once,
/// although three tries before it failed.
#[tokio::test]
async fn startup_follows_the_run_of_a_quiet_chat_before_it_sends_again() {
    use crate::summary::two_pass::turn_one::fixture::{keep_dispatched, visits};

    let _serial = SERIAL.lock().await;
    let now = crate::summary::account_wait::now_ms();
    for (next, sent_again) in [
        (json!(null), true),
        // The state that said "under way" could not be saved before the
        // restart, so the older one still names a time. It decides about the
        // next run, not about the one in flight.
        (json!({"at_ms": now + 1_800_000, "cause": "failure"}), false),
    ] {
        let mut fixture = cold_chat_with(transcript(316), setup_request()).await;
        save_interrupted_wrapup(
            &fixture,
            json!({"tries": 3, "next": next, "stopped": false,
                   "expires_ms": now + 3_600_000, "under_way": sent_again}),
        );
        let store = crate::store::Store::open(&fixture.path("sessions.db")).unwrap();
        let mut saved = store.load(&source()).unwrap();
        saved.setup_scope.get_or_insert_default().project = Some(crate::route::Project {
            id: "pj-quiet".into(),
            root: fixture.dir.path().display().to_string(),
        });
        store.save(&source(), &saved).unwrap();
        // Another pack than the one a chat without a saved context counts as.
        let context = crate::memory_profile::desk_tests::context();
        assert!(store.write_project_context(&source(), &context));
        let db = crate::context_db::ContextDb::open(&fixture.path("context.db")).unwrap();
        keep_dispatched(
            &db,
            "pj-quiet",
            &source(),
            Some(&context),
            (182, 316),
            true,
            None,
        );

        fixture.restart();
        fixture.module.resume_saved_wrapups().await;
        assert_eq!(visits(&db), Some(1));
        if sent_again {
            wait_for_selects(&fixture, 1).await;
        }
        fixture.module.idle(&source()).await.unwrap();
        let selects = fixture.lists.selects.load(Ordering::SeqCst);
        assert_eq!(selects > 0, sent_again);
    }
}

#[tokio::test]
async fn startup_does_not_resume_a_stopped_waiting_or_moving_wrapup() {
    use crate::agent_data::journal::{Moving, MovingState};
    use crate::summary::account_wait::Party;

    let _serial = SERIAL.lock().await;
    for (stopped, party, moving, switching) in [
        (true, None, false, false),
        (false, Some(Party::Account), false, false),
        (false, Some(Party::Person), false, false),
        (false, None, true, false),
        (false, None, false, true),
    ] {
        let mut fixture = cold_chat_with(transcript(316), setup_request()).await;
        let until = crate::summary::account_wait::now_ms() + 60_000;
        save_interrupted_wrapup(
            &fixture,
            json!({"tries": 0, "next": null, "stopped": stopped, "wait": party.map(|p| (p, until)),
                   "expires_ms": until + 60_000}),
        );
        fixture.restart();
        if moving {
            fixture
                .module
                .journal()
                .change(|contents| {
                    contents
                        .session_mut("thalamus", "opencode2", "oc-synthetic")
                        .moving = Some(Moving {
                        cut: "0123456789abcdef0123456789abcdef".into(),
                        state: MovingState::Frozen,
                    });
                })
                .unwrap();
        }
        let _hold = switching.then(|| {
            fixture
                .module
                .journal()
                .hold_for_switch(
                    &[("opencode2".into(), "oc-synthetic".into())],
                    SwitchKind::Run,
                    &destination(),
                )
                .unwrap()
        });

        let waiting = fixture.module.resume_saved_wrapups().await;
        let again: Vec<i64> = waiting.iter().map(|wrapup| wrapup.at_ms).collect();
        let account = party == Some(Party::Account);
        assert_eq!(
            again,
            account.then_some(until).into_iter().collect::<Vec<_>>()
        );
        if stopped || moving || switching {
            assert!(!fixture.module.has_worker("opencode2", "oc-synthetic"));
        } else {
            fixture.module.idle(&source()).await.unwrap();
        }
        assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 0);
    }
}

/// What a runner answers for a chat until the credential vault is open.
fn vault_locked() -> crate::client::ClientError {
    crate::client::ClientError::refused("transient", "Waiting for the Credential Vault.")
}

/// A wrap-up a restart interrupted while it waited for its next try, which is
/// due by now.
async fn cold_chat_with_a_due_retry() -> Fixture {
    let mut fixture = cold_chat_with(transcript(316), setup_request()).await;
    let now = crate::summary::account_wait::now_ms();
    save_interrupted_wrapup(
        &fixture,
        json!({"tries": 2, "next": {"at_ms": now - 60_000, "cause": "failure"}, "stopped": false,
               "expires_ms": now + 3_600_000}),
    );
    fixture.restart();
    fixture
}

/// Each round asks the chats that could not be read once more, later each
/// time, and the first one that can read the chat starts the summary.
#[tokio::test]
async fn startup_tries_an_interrupted_wrapup_again_until_its_chat_can_be_read() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat_with_a_due_retry().await;
    let module = &fixture.module;
    let locked = || {
        let mut answers = fixture.lists.read_answers.lock().unwrap();
        answers.push_back(Err(vault_locked()));
    };

    let before = crate::summary::account_wait::now_ms();
    locked();
    let waiting = module.resume_saved_wrapups().await;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].session, source());
    assert_eq!(waiting[0].tries, 1);
    assert!(waiting[0].at_ms >= before + 60_000);

    locked();
    let waiting = module.resume_wrapups(waiting).await;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].tries, 2);
    assert!(waiting[0].at_ms >= before + 120_000);
    assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 0);

    assert!(module.resume_wrapups(waiting).await.is_empty());
    wait_for_selects(&fixture, 1).await;
    module.idle(&source()).await.unwrap();
}

/// The module that knows the chat's memory pack may start later than this one,
/// or the pack may be gone. The wrap-up waits for it a few tries, its timer as
/// well, and then goes on, because a harness switch can be waiting for it.
#[tokio::test]
async fn startup_waits_a_few_tries_for_a_chats_memory_pack() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat_with_a_due_retry().await;
    let module = &fixture.module;
    let mut context = crate::memory_profile::desk_tests::context();
    context.profile.name = Some("@acme/not-on-this-computer".into());
    let store = crate::store::Store::open(&fixture.path("sessions.db")).unwrap();
    assert!(store.write_project_context(&source(), &context));

    let mut waiting = module.resume_saved_wrapups().await;
    for tries in 1..=4 {
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].tries, tries);
        module.idle(&source()).await.unwrap();
        assert_eq!(fixture.lists.selects.load(Ordering::SeqCst), 0);
        waiting = module.resume_wrapups(waiting).await;
    }
    assert!(waiting.is_empty());
    wait_for_selects(&fixture, 1).await;
    module.idle(&source()).await.unwrap();
}

/// The task that starts with the module keeps asking by itself.
#[tokio::test]
async fn startup_goes_on_with_a_wrapup_by_itself_once_the_vault_opens() {
    let _serial = SERIAL.lock().await;
    let fixture = cold_chat_with_a_due_retry().await;
    fixture
        .lists
        .read_answers
        .lock()
        .unwrap()
        .extend([Err(vault_locked()), Err(vault_locked())]);

    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let clock = (crate::summary::account_wait::now_ms(), started);
    let going_on = crate::summary::account_wait::TEST_CLOCK
        .scope(clock, fixture.module.go_on_with_saved_wrapups());
    // The worker reads its chat on real threads. If the paused clock ran on
    // meanwhile, hours would pass and the wrap-up would expire. So a minute
    // passes only when the worker has nothing left to do.
    let minutes = async {
        loop {
            match fixture.module.idle(&source()).await {
                Ok(()) => tokio::time::advance(Duration::from_secs(60)).await,
                Err(_) => tokio::task::yield_now().await,
            }
        }
    };
    crate::embedding::circuit_tests::without_auto_advance("the tries", async {
        tokio::select! {
            () = going_on => {}
            () = minutes => {}
        }
    })
    .await;
    assert!(started.elapsed() >= Duration::from_secs(180));
    tokio::time::resume();

    wait_for_selects(&fixture, 1).await;
    fixture.module.idle(&source()).await.unwrap();
}
