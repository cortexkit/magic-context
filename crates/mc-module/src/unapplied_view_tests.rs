//! A chat whose last view the runner accepted and never reported applying,
//! because its run ended first: after two hours without a job its worker
//! ends, and the chat comes back from its saved state as after a restart.

use super::*;
use cortexkit_role_compaction::view::ViewRefusal;

/// A chat whose runner accepted a view that removes message `b` and then
/// took no step.
async fn unapplied() -> Fixture {
    let f = Fixture::new("worker", false).await;
    f.module
        .tool(&f.route, "ctx_reduce", json!({"drop": "2"}))
        .await
        .unwrap();
    f.notice(1, None, Some(70_000)).await;
    assert_eq!(f.client().offered.lock().unwrap().len(), 1);
    f.drain_quiet_work().await;
    f
}

/// The same chat in a module started over the stores of `before`.
fn restarted(before: Fixture) -> Fixture {
    let Fixture {
        module,
        route,
        setup,
        conditions,
        _dir,
        ..
    } = before;
    let client = Client::default();
    let earlier = &module.inner.client;
    *client.entries.lock().unwrap() = earlier.entries.lock().unwrap().clone();
    *client.offered.lock().unwrap() = earlier.offered.lock().unwrap().clone();
    let module = Module::new(
        client,
        Settings::default(),
        Some(ContextDb::open(&_dir.path().join("context.db")).unwrap()),
        Some(Store::open(&_dir.path().join("sessions.db")).unwrap()),
    );
    Fixture {
        module,
        route,
        setup,
        conditions,
        _hold: None,
        _dir,
    }
}

/// Wait until two hours without a job have passed and the worker has ended.
async fn wait_until_dropped(f: &Fixture) {
    let worker = f.running_worker().expect("the view keeps the worker");
    let saved = f.saved();
    wait_past_quiet_deadline(QUIET_CARRY_TTL - QUIET_AFTER).await;
    assert!(f.running_worker().is_some(), "dropped before two hours");
    wait_for_worker_exit(&worker, QUIET_AFTER * 2).await;
    assert!(
        !f.module.has_worker("mock", "s1"),
        "something of the chat stays in memory"
    );
    assert_eq!(f.saved(), saved, "the saved state is left alone");
}

#[tokio::test(start_paused = true)]
async fn quiet_a_chat_left_on_an_unapplied_view_comes_back_as_after_a_restart() {
    for refused in [false, true] {
        let dropped = unapplied().await;
        wait_until_dropped(&dropped).await;
        let restarted = restarted(unapplied().await);

        let mut left = Vec::new();
        for f in [&dropped, &restarted] {
            // The runner's next notice finds no chat, so it sets it up.
            let mut conditions = f.conditions.clone();
            conditions.statement_seq = Some(3);
            assert_eq!(
                f.module.notice(f.key(), NoticeRequest::new(2, conditions)),
                Ok(NoticeAnswer::SetupRequired)
            );
            let mut setup = f.setup.clone();
            setup.statement_seq = Some(4);
            if refused {
                *f.client().refuse.lock().unwrap() = Some(ViewRefusal::StalePart {
                    mid: "b".into(),
                    part: "p".into(),
                });
            } else {
                let view = f.client().offered.lock().unwrap()[0].clone();
                setup.applied_view = Some(view.applied());
                *f.client().applied.lock().unwrap() = Some(view);
            }
            f.module.setup(f.route.clone(), setup).unwrap();
            f.module.idle_foreground(f.key()).await.unwrap();

            let saved = f.saved();
            assert_eq!(saved["unconfirmed"], json!([]), "the view is settled");
            let offers = f.client().offered.lock().unwrap().len();
            if refused {
                assert_eq!(offers, 2, "the view was not offered again");
                assert_eq!(saved["queued"], json!([["b", "p"]]), "the removal is lost");
            } else {
                assert_eq!(offers, 1, "an applied view was offered again");
                assert_eq!(saved["queued"], json!([]));
                // The next view carries the earlier removal on.
                f.drop_tag(3, 4, 72_000).await;
            }
            let views = f.client().offered.lock().unwrap().clone();
            let mut reads = f.app_reads().await;
            for read in &mut reads {
                // A digest over the whole answer, the stamps' times included.
                read["version"] = json!(null);
            }
            left.push((views, f.saved(), reads));
        }
        assert_eq!(left[0].0, left[1].0, "views, refused: {refused}");
        assert_eq!(left[0].1, left[1].1, "saved state, refused: {refused}");
        assert_eq!(left[0].2, left[1].2, "app reads, refused: {refused}");
    }
}
