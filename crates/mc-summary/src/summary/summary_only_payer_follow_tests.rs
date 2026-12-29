use super::*;
use crate::summary::payer::{self, Exit, Gate};

async fn rest_and_recover_projectless_run(code: &'static str) {
    let (_dir, db) = store();
    let mut job = job();
    job.project = None;
    job.memory_enabled = false;
    let mut runner = Runner::new(End::Completed);
    runner.linked = true;
    *runner.payer_scope_refusal.lock().unwrap() = Some(code);
    *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");

    let result = run::run(&runner, Some(&db), &job).await;
    assert!(matches!(
        result,
        Err(SummaryError::Payer(Exit::Unreachable {
            changed: false,
            ..
        }))
    ));
    assert_eq!(
        super::super::payer_gate(&db, &job.session),
        Some(Gate::Resting)
    );
    as_earlier_process(&db);
    assert_eq!(
        super::super::payer_gate(&db, &job.session),
        Some(Gate::Resting)
    );
    assert!(Gate::Resting.blocks(i64::MAX, u64::MAX));
    let rows = records(&db);
    let [(state, Some(child), saved)] = rows.as_slice() else {
        panic!("{rows:?}")
    };
    assert_eq!(state, "dispatched");
    assert_eq!(saved["runId"], RUN);
    assert_eq!(saved["sendId"], runner.sends.lock().unwrap()[0].1.send_id);
    assert_eq!(
        *runner.unscoped_queries.lock().unwrap(),
        [(child.clone(), RUN.into())]
    );

    *runner.payer_unscoped_refusal.lock().unwrap() = None;
    let follow = following(&db, &job).expect("the resting send survives restart");
    let result = run::run(&runner, Some(&db), &follow)
        .await
        .unwrap()
        .unwrap();
    publish(&db, &job, &result);
    assert_eq!(states_of(&db), ["published"]);
    assert_eq!(super::super::payer_gate(&db, &job.session), None);
    assert_eq!(runner.sends(), 1);
    assert_eq!(
        *runner.unscoped_queries.lock().unwrap(),
        [(child.clone(), RUN.into()), (child.clone(), RUN.into())]
    );
}

#[tokio::test]
async fn projectless_billing_owner_changed_rests_across_restart_and_reads_the_original_run() {
    rest_and_recover_projectless_run(payer::OWNER_CHANGED).await;
}

#[tokio::test]
async fn projectless_scope_parent_ended_rests_across_restart_and_reads_the_original_run() {
    rest_and_recover_projectless_run(payer::ENDED).await;
}
