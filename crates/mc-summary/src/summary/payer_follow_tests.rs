use super::*;
use crate::summary::payer::{self, Exit, Gate};
use cortexkit_role_llm_runner::send::states as send_states;

#[tokio::test]
async fn payer_holds_survive_restart_without_a_send_or_model_failure() {
    for (code, waits_for_setup) in [
        (payer::PENDING, false),
        (payer::ENDED, true),
        (payer::NOT_PERMITTED, true),
    ] {
        let (_dir, db) = store();
        let job = job();
        let runner = Runner::new(End::Completed);
        *runner.send_transport.lock().unwrap() = Some(Arc::new(move |_, _| {
            Box::pin(async move { Err(ClientError::refused(code, "scope refused before send")) })
        }));

        let result = run::run(&runner, Some(&db), &job).await;
        assert!(
            matches!(result, Err(SummaryError::Payer(Exit::Held { code: actual, .. })) if actual == code),
            "{result:?}"
        );
        as_earlier_process(&db);

        let gate = super::super::payer_gate(&db, &job.session).unwrap();
        if waits_for_setup {
            assert_eq!(gate, Gate::Setup);
            assert!(gate.blocks(i64::MAX, u64::MAX));
        } else {
            let Gate::Timed { until_ms } = gate else {
                panic!("{gate:?}")
            };
            assert!(gate.blocks(until_ms - 1, 0));
            assert!(!gate.blocks(until_ms, 0));
        }
        assert_eq!(runner.sends(), 0);
        assert_eq!(*runner.selects.lock().unwrap(), 1);
        assert!(runner.reports().is_empty());
    }
}

#[tokio::test]
async fn payer_scope_end_uses_the_original_unscoped_result_once() {
    let (_dir, db) = store();
    let job = job();
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job).await;
    *runner.payer_scope_refusal.lock().unwrap() = Some(payer::ENDED);

    let follow = following(&db, &job).unwrap();
    let result = run::run(&runner, Some(&db), &follow)
        .await
        .unwrap()
        .unwrap();
    publish(&db, &job, &result);

    assert_eq!(runner.sends(), 1);
    let sent = runner.sends.lock().unwrap();
    assert_eq!(
        *runner.unscoped_queries.lock().unwrap(),
        [(sent[0].0.clone(), RUN.into())]
    );
}

#[tokio::test]
async fn payer_rest_can_be_woken_after_a_busy_visit_write() {
    let (_dir, db) = store();
    let job = job();
    let mut runner = Runner::new(End::ScopeEnded);
    runner.linked = true;
    assert!(matches!(
        run::run(&runner, Some(&db), &job).await,
        Err(SummaryError::Payer(Exit::Unreachable { .. }))
    ));
    let blocker = rusqlite::Connection::open(&db.path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(following(&db, &job).is_none());
    blocker.execute_batch("ROLLBACK").unwrap();
    *runner.end.lock().unwrap() = End::Completed;
    assert_eq!(payer_gate(&db, &job.session), Some(Gate::Resting));
    assert_eq!(states_of(&db), ["dispatched"]);
    let next = following(&db, &job).expect("the parked send should still be listed");
    assert!(run::run(&runner, Some(&db), &next).await.unwrap().is_some());
    assert_eq!(runner.sends(), 1);
}

#[test]
fn payer_failed_visit_cannot_relist_a_stage_that_lost_the_gate() {
    use super::super::{at_start, chat_of, gates, relist_resting};
    let (_dir, db) = store();
    let chat = chat_of(&job().session);
    for (stage, gate) in [("new", Gate::Resting), ("old", Gate::Setup)] {
        gates()
            .lock()
            .unwrap()
            .entry(db.path.clone())
            .or_default()
            .insert(chat.clone(), (stage.to_owned(), gate));
        relist_resting(&db, chat.clone(), "old".to_owned());
        assert!(at_start()
            .lock()
            .unwrap()
            .get(&db.path)
            .and_then(|chats| chats.get(&chat))
            .is_none());
    }
}

#[test]
fn payer_failed_visit_cannot_overwrite_a_listed_send() {
    use super::super::{chat_of, gates, relist, relist_resting, take_listed};
    let (_dir, db) = store();
    let chat = chat_of(&job().session);
    gates()
        .lock()
        .unwrap()
        .entry(db.path.clone())
        .or_default()
        .insert(chat.clone(), ("old".to_owned(), Gate::Resting));
    relist(&db, chat.clone(), "new".to_owned());
    relist_resting(&db, chat.clone(), "old".to_owned());
    assert_eq!(take_listed(&db, &chat).as_deref(), Some("new"));
}

#[tokio::test]
async fn payer_scope_ended_result_is_special_only_for_a_linked_child() {
    for linked in [false, true] {
        let (_dir, db) = store();
        let job = job();
        let mut runner = Runner::new(End::ScopeEnded);
        runner.linked = linked;
        let result = run::run(&runner, Some(&db), &job).await;
        assert_eq!(
            matches!(result, Err(SummaryError::Payer(Exit::Unreachable { .. }))),
            linked
        );
        as_earlier_process(&db);
        assert_eq!(
            super::super::payer_gate(&db, &job.session),
            linked.then_some(Gate::Resting)
        );
        assert_eq!(
            runner.unscoped_queries.lock().unwrap().len(),
            usize::from(linked)
        );
    }
}

#[tokio::test]
async fn payer_rest_then_lost_across_restarts_keeps_the_ids_and_requires_new_history() {
    let (_dir, db) = store();
    let mut job = job();
    job.newest_at_send = 20;
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job).await;
    *runner.payer_scope_refusal.lock().unwrap() = Some(payer::ENDED);
    *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");
    let follow = following(&db, &job).unwrap();
    let answer = run::run(&runner, Some(&db), &follow).await;
    assert!(matches!(
        answer,
        Err(SummaryError::Payer(Exit::Unreachable {
            changed: false,
            ..
        }))
    ));
    drop(follow);
    as_earlier_process(&db);
    assert_eq!(
        super::super::payer_gate(&db, &job.session),
        Some(Gate::Resting)
    );
    assert_eq!(runner.sends(), 1);
    assert_eq!(runner.unscoped_queries.lock().unwrap().len(), 1);

    *runner.payer_scope_refusal.lock().unwrap() = Some(payer::IDENTITY_CHANGED);
    let follow = following(&db, &job).unwrap();
    let answer = run::run(&runner, Some(&db), &follow).await;
    assert!(matches!(
        answer,
        Err(SummaryError::Payer(Exit::Unreachable { changed: true, .. }))
    ));
    drop(follow);
    as_earlier_process(&db);
    let gate = super::super::payer_gate(&db, &job.session).unwrap();
    assert!(gate.blocks(i64::MAX, 20));
    assert!(!gate.blocks(i64::MAX, 21));
    assert!(following(&db, &job).is_none());
    assert_eq!(runner.sends(), 1);
    let rows = records(&db);
    let [(state, Some(child), saved)] = rows.as_slice() else {
        panic!("{rows:?}")
    };
    assert_eq!(state, "superseded");
    assert_eq!(saved["runId"], RUN);
    assert_eq!(saved["sendId"], child.as_str());
    assert_eq!(runner.unscoped_queries.lock().unwrap().len(), 2);
    assert!(runner.reports().is_empty());
}

#[tokio::test]
async fn payer_owner_change_retries_proved_non_delivery_in_a_new_child() {
    let (_dir, db) = store();
    let runner = Runner::new(End::Completed);
    *runner.payer_non_delivery.lock().unwrap() = [payer::OWNER_CHANGED].into();
    let result = run::run(&runner, Some(&db), &job()).await.unwrap();
    assert!(result.is_some());
    assert_eq!(*runner.selects.lock().unwrap(), 1);
    let sends = runner.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_ne!(sends[0].0, sends[1].0);
    assert_ne!(sends[0].1.send_id, sends[1].1.send_id);
    assert!(runner
        .reports()
        .iter()
        .all(|(outcome, _)| *outcome == Outcome::Completed));
}

#[tokio::test]
async fn payer_owner_change_after_restart_uses_the_original_receipt_before_a_replacement() {
    let (_dir, db) = store();
    let mut job = job();
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job).await;
    let send_id = runner.sends.lock().unwrap()[0].1.send_id.clone();
    *runner.payer_scope_refusal.lock().unwrap() = Some(payer::OWNER_CHANGED);
    *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");
    let mut receipt = SendReply::new(send_states::NOT_DELIVERED);
    receipt.reason = Some(payer::OWNER_CHANGED.into());
    *runner.send_receipt.lock().unwrap() = Some((send_id.clone(), receipt));

    let follow = following(&db, &job).unwrap();
    let result = run::run(&runner, Some(&db), &follow).await;
    assert!(matches!(
        result,
        Err(SummaryError::Payer(Exit::Held {
            retry_now: true,
            ..
        }))
    ));
    assert_eq!(*runner.receipt_queries.lock().unwrap(), [send_id]);
    assert_eq!(runner.sends(), 1);
    assert!(runner.reports().is_empty());
    drop(follow);

    *runner.payer_scope_refusal.lock().unwrap() = None;
    job.payer_replacement = true;
    assert!(run::run(&runner, Some(&db), &job).await.unwrap().is_some());
    let sends = runner.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_ne!(sends[0].0, sends[1].0);
    assert_ne!(sends[0].1.send_id, sends[1].1.send_id);
}

fn receipt_for_original_send(runner: &Runner, state: &str, run_id: &str) {
    let send_id = runner.sends.lock().unwrap()[0].1.send_id.clone();
    let mut receipt = SendReply::new(state);
    receipt.run_id = Some(run_id.into());
    *runner.send_receipt.lock().unwrap() = Some((send_id, receipt));
}

fn assert_payer_rest_preserves_dispatch(
    db: &ContextDb,
    job: &Request,
    runner: &Runner,
    result: Result<Option<Summarized>, SummaryError>,
) {
    let sent = runner.sends.lock().unwrap();
    let [(child, send)] = sent.as_slice() else {
        panic!("expected one send, got {}", sent.len())
    };
    let Err(SummaryError::Payer(Exit::Unreachable {
        changed: false,
        ids,
        ..
    })) = result
    else {
        panic!("expected the dispatched run to rest, got {result:?}");
    };
    assert_eq!(
        (&ids.child, &ids.send, ids.run.as_deref()),
        (child, &send.send_id, Some(RUN))
    );
    as_earlier_process(db);
    assert_eq!(
        super::super::payer_gate(db, &job.session),
        Some(Gate::Resting)
    );
    let rows = records(db);
    let [(state, Some(saved_child), request)] = rows.as_slice() else {
        panic!("{rows:?}")
    };
    assert_eq!(state, "dispatched");
    assert_eq!(saved_child, child);
    assert_eq!(request["sendId"], send.send_id.as_str());
    assert_eq!(request["runId"], RUN);
}

#[tokio::test]
async fn payer_wake_keeps_dispatch_when_receipt_says_the_send_was_delivered() {
    for (receipt_state, active_reads) in [(states::ACTIVE, None), (send_states::FINISHED, Some(0))]
    {
        let (_dir, db) = store();
        let job = job();
        let runner = Runner::new(End::ScopeEnded);
        send_and_stop(&runner, &db, &job).await;
        *runner.payer_scope_refusal.lock().unwrap() = Some(payer::ENDED);
        *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");
        let follow = following(&db, &job).unwrap();
        let result = run::run(&runner, Some(&db), &follow).await;
        drop(follow);
        assert_payer_rest_preserves_dispatch(&db, &job, &runner, result);

        *runner.payer_scope_refusal.lock().unwrap() = None;
        *runner.active_reads.lock().unwrap() = active_reads;
        receipt_for_original_send(&runner, receipt_state, RUN);
        let wake = following(&db, &job).unwrap();
        let result = run::run(&runner, Some(&db), &wake).await;
        assert_payer_rest_preserves_dispatch(&db, &job, &runner, result);
    }
}

async fn named_run_with_receipt_remains_resting(receipt_state: &str, receipt_run_id: &str) {
    let (_dir, db) = store();
    let job = job();
    let mut runner = Runner::new(End::ScopeEnded);
    runner.linked = true;
    send_and_stop(&runner, &db, &job).await;
    *runner.status_state.lock().unwrap() = Some(states::ERROR);
    *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");
    receipt_for_original_send(&runner, receipt_state, receipt_run_id);
    let follow = following(&db, &job).unwrap();
    let result = run::run(&runner, Some(&db), &follow).await;
    assert_payer_rest_preserves_dispatch(&db, &job, &runner, result);
}

#[tokio::test]
async fn payer_named_run_end_keeps_dispatch_when_receipt_says_the_send_was_delivered() {
    named_run_with_receipt_remains_resting(send_states::FINISHED, RUN).await;
}

#[tokio::test]
async fn payer_non_delivery_receipt_for_another_run_cannot_release_dispatch() {
    named_run_with_receipt_remains_resting(send_states::NOT_DELIVERED, "run-2").await;
}

async fn repeated_owner_changes_hold_after_sends(payer_replacement: bool, expected_sends: usize) {
    let (_dir, db) = store();
    let mut job = job();
    job.payer_replacement = payer_replacement;
    let runner = Runner::new(End::Completed);
    *runner.payer_non_delivery.lock().unwrap() = [payer::OWNER_CHANGED; 3].into();

    let result = run::run(&runner, Some(&db), &job).await;
    assert_eq!(runner.sends(), expected_sends, "{result:?}");
    let Err(SummaryError::Payer(Exit::Held {
        code: payer::OWNER_CHANGED,
        retry_now: false,
        ids,
    })) = result
    else {
        panic!("expected a payer hold, got {result:?}");
    };
    let sent = runner.sends.lock().unwrap();
    let (child, request) = sent.last().unwrap();
    assert_eq!((&ids.child, &ids.send), (child, &request.send_id));
    let distinct = sent.iter().map(|(child, _)| child).collect::<BTreeSet<_>>();
    assert_eq!(distinct.len(), expected_sends);
    assert!(runner.reports().is_empty());
}

#[tokio::test]
async fn payer_owner_change_allows_at_most_one_immediate_replacement_per_job() {
    repeated_owner_changes_hold_after_sends(false, 2).await;
}

#[tokio::test]
async fn payer_replacement_job_cannot_start_another_replacement() {
    repeated_owner_changes_hold_after_sends(true, 1).await;
}

#[tokio::test]
async fn payer_returning_to_the_first_owner_does_not_replace_a_resting_dispatch() {
    use crate::client::Payer;
    let (_dir, db) = store();
    let mut job = job();
    let first = Payer::project(Some("first"));
    job.payer = first.clone();
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job).await;
    *runner.payer_scope_refusal.lock().unwrap() = Some(payer::ENDED);
    *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");
    job.payer = Payer::project(Some("next"));
    let follow = following(&db, &job).unwrap();
    assert!(matches!(
        run::run(&runner, Some(&db), &follow).await,
        Err(SummaryError::Payer(Exit::Unreachable {
            changed: false,
            ..
        }))
    ));
    drop(follow);
    assert_eq!(runner.sends(), 1);

    as_earlier_process(&db);
    job.payer = first.clone();
    *runner.payer_scope_refusal.lock().unwrap() = None;
    let follow = following(&db, &job).unwrap();
    let result = run::run(&runner, Some(&db), &follow)
        .await
        .unwrap()
        .unwrap();
    publish(&db, &job, &result);

    assert_eq!(runner.sends(), 1);
    assert!(runner
        .payer_reads
        .lock()
        .unwrap()
        .iter()
        .all(|payer| *payer == first));
    assert_eq!(runner.unscoped_queries.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn payer_receipt_identifies_a_live_run_without_resending() {
    let (_dir, db) = store();
    let job = job();
    let mut runner = Runner::new(End::Completed);
    runner.linked = true;
    let runner = Arc::new(runner);
    *runner.active_reads.lock().unwrap() = None;
    let weak = Arc::downgrade(&runner);
    *runner.send_transport.lock().unwrap() = Some(Arc::new(move |_, request| {
        let runner = weak.upgrade().unwrap();
        Box::pin(async move {
            let mut receipt = runner.send_receipt.lock().unwrap();
            if let Some((sent, _)) = receipt.as_ref() {
                assert_eq!(sent, &request.send_id);
                return Err(ClientError::refused(
                    payer::IDENTITY_CHANGED,
                    "scope changed during reattachment",
                ));
            }
            *receipt = Some((
                request.send_id,
                SendReply::new(states::ACTIVE).with_run_id(RUN),
            ));
            Err(ClientError::unanswered("lost send reply"))
        })
    }));
    let Err(SummaryError::Payer(exit)) = run::run(runner.as_ref(), Some(&db), &job).await else {
        panic!("expected payer recovery")
    };
    assert_eq!(runner.unscoped_queries.lock().unwrap().len(), 1);
    assert_eq!(exit.ids().run.as_deref(), Some(RUN));
    assert_eq!(
        (states_of(&db), payer_gate(&db, &job.session)),
        (vec!["dispatched".to_owned()], Some(Gate::Resting))
    );
}
