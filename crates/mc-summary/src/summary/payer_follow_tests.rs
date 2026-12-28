use super::*;
use crate::summary::payer::{self, Exit, Gate};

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
    *runner.payer_non_delivery.lock().unwrap() = Some(payer::OWNER_CHANGED);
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
    let mut receipt = SendReply::new(cortexkit_role_llm_runner::send::states::NOT_DELIVERED);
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
