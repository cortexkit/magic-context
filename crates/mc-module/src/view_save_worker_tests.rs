//! In which transactions a chat's worker saves its state and the decisions
//! about its views.

use super::*;
use cortexkit_role_compaction::ride::RideCause;
use std::collections::BTreeSet;

type Transactions = Arc<Mutex<Vec<BTreeSet<String>>>>;

/// Of the transactions since the last call, those that wrote the state or a
/// view decision, each with which of the two it wrote.
fn take(committed: &Transactions) -> Vec<Vec<String>> {
    std::mem::take(&mut *committed.lock().unwrap())
        .into_iter()
        .map(|tables| {
            tables
                .into_iter()
                .filter(|table| matches!(table.as_str(), "sessions" | "view_decisions"))
                .collect::<Vec<_>>()
        })
        .filter(|tables| !tables.is_empty())
        .collect()
}

const BOTH: [&str; 2] = ["sessions", "view_decisions"];

/// Every commit of `sessions.db` syncs the disk, so what one step saves
/// about a view takes one: the offer with the state saved before the view
/// goes out, whether ck-mc sends it after a notice or answers a ride with it,
/// and the confirmation with the state that no longer waits for it.
#[tokio::test(start_paused = true)]
async fn a_view_decision_is_saved_in_one_transaction_with_the_chats_state() {
    let f = Fixture::new("worker", true).await;
    let stamp = |tag: &'static str| f.module.tool(&f.route, "ctx_reduce", json!({"drop": tag}));
    stamp("2").await.unwrap();
    f.module.idle_foreground(f.key()).await.unwrap();
    let committed = f.module.inner.store.as_ref().unwrap().watch_transactions();

    f.notice(1, None, Some(70_000)).await;
    let offered = f.client().offered.lock().unwrap().last().cloned();
    assert!(offered.is_some(), "the notice hands a view over");
    let saves = take(&committed);
    assert_eq!(saves[0], BOTH, "{saves:?}");

    *f.client().applied.lock().unwrap() = offered;
    f.notice(2, None, Some(10_000)).await;
    assert_eq!(take(&committed), [BOTH], "the view is confirmed");

    stamp("3").await.unwrap();
    f.module.idle_foreground(f.key()).await.unwrap();
    take(&committed);
    let mut conditions = f.conditions.clone();
    conditions.statement_seq = Some(10);
    conditions.last_prompt_tokens = Some(10_000);
    let mut ride = RideRequest::new(vec![RideCause::OverLimit], 1_500, conditions);
    ride.request_tokens = Some(120_000);
    ride.applied_view = f
        .client()
        .applied
        .lock()
        .unwrap()
        .as_ref()
        .map(View::applied);
    let answer = f.module.ride(f.key(), ride).await.unwrap();
    assert!(matches!(answer, RideAnswer::View { .. }), "{answer:?}");
    f.module.idle_foreground(f.key()).await.unwrap();
    let saves = take(&committed);
    assert_eq!(saves[0], BOTH, "{saves:?}");
}
