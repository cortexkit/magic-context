use super::*;
use crate::agent_data::moved::{Install, NOT_MOVED};
use std::time::Duration;

const PLAIN: &str = "f0e1d2c3b4a5968778695a4b3c2d1e0f";

async fn closed() -> Machine {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", PROJECT);
    a.archive(ARCHIVED, &["s1"]).await;
    for cut in [RESTORE, RESTORE_AGAIN, PLAIN] {
        restore_file(&a.shared, ARCHIVED, cut, "s1");
    }
    a
}

async fn competitor(a: &Machine, which: &str) {
    match which {
        "restore" => {
            if a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
                .await
                .is_ok()
            {
                a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
                    .await
                    .unwrap();
            }
        }
        "move" => {
            if a.op("import", PLAIN, &["s1"]).await.is_ok() {
                a.op("activate", PLAIN, &["s1"]).await.unwrap();
            }
        }
        "archive" => {
            let _ = a.op("prepare", ARCHIVED_SECOND, &["s1"]).await;
        }
        "recover" => a.module.inner.agent_data.recover(&a.module).await,
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_g3_interleave_at_every_point() {
    let probe = closed().await;
    let mut phases = Vec::new();
    for phase in ["import", "activate"] {
        let plan = Plan::record();
        crash::PLAN
            .scope(
                Arc::clone(&plan),
                probe.restore(phase, RESTORE, Some(ARCHIVED), &["s1"]),
            )
            .await
            .unwrap();
        phases.push((phase, plan.passed()));
    }
    let mut exercised = 0;
    for (phase, points) in phases {
        for (index, point) in points.iter().enumerate() {
            let occurrence = points[..index].iter().filter(|p| *p == point).count();
            for other in ["restore", "move", "archive", "recover"] {
                if point.starts_with("commit ") && other != "recover" {
                    continue;
                }
                let a = closed().await;
                if phase == "activate" {
                    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
                        .await
                        .unwrap();
                }
                let plan = Plan::at(point, occurrence, Mode::Pause);
                let (reply, ()) = tokio::time::timeout(Duration::from_secs(30), async {
                    tokio::join!(
                        crash::PLAN.scope(
                            Arc::clone(&plan),
                            a.restore(phase, RESTORE, Some(ARCHIVED), &["s1"])
                        ),
                        async {
                            plan.reached().await;
                            let next = competitor(&a, other);
                            tokio::pin!(next);
                            if other == "recover" && phase == "activate" {
                                // The same-cut recovery may wait for the
                                // paused call's lock. Resume it first.
                                if tokio::time::timeout(Duration::from_millis(20), &mut next)
                                    .await
                                    .is_err()
                                {
                                    plan.go_on();
                                    next.await;
                                    return;
                                }
                            } else {
                                next.await;
                            }
                            plan.go_on();
                        }
                    )
                })
                .await
                .unwrap_or_else(|_| panic!("{phase} {point} with {other} timed out"));
                if phase == "import" && reply.is_ok() {
                    let _ = a
                        .restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
                        .await;
                }
                let journal = a.module.journal().contents().unwrap();
                let held = journal
                    .session(RUNNER, HARNESS, "s1")
                    .and_then(|e| e.moving.as_ref());
                for (id, cut) in &journal.cuts {
                    use cortexkit_role_agent_data::step::Step;
                    if matches!(cut.step, Step::Imported | Step::Prepared | Step::Exported)
                        && cut
                            .imported
                            .iter()
                            .chain(&cut.prepared)
                            .any(|p| p.session == "s1")
                    {
                        assert_eq!(
                            held.map(|m| &m.cut),
                            Some(id),
                            "{phase} {point} with {other}"
                        );
                    }
                }
                if let Some(hold) = held {
                    assert!(
                        journal.cuts.contains_key(&hold.cut),
                        "{phase} {point} with {other}"
                    );
                }
                exercised += 1;
            }
        }
    }
    assert!(exercised >= 47);
    eprintln!("{exercised} interleavings, no lost hold");
}

#[tokio::test]
async fn r2_crash_at_every_write_of_an_other_lineage_activate() {
    async fn staged() -> (Machine, String) {
        let a = closed().await;
        let older = a.marked_fingerprint("s1");
        a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        a.conn().execute_batch("UPDATE notes SET content='newer note'; UPDATE memory_pending_facts SET state='applied';").unwrap();
        publication(&a.conn(), "pub-s1-later", "s1", PROJECT);
        fact(&a.conn(), "pub-s1-later", 0, "applied", None);
        seed_discarded_state(&a.conn());
        a.archive(ARCHIVED_SECOND, &["s1"]).await;
        restore_file(&a.shared, ARCHIVED, RESTORE_THIRD, "s1");
        a.restore("import", RESTORE_THIRD, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        (a, older)
    }
    let (probe, _) = staged().await;
    let plan = Plan::record();
    stopped_at(
        &plan,
        probe.restore("activate", RESTORE_THIRD, Some(ARCHIVED), &["s1"]),
    )
    .await
    .unwrap()
    .unwrap();
    let points = plan.passed();
    assert_eq!(points.len(), 54);
    for (index, point) in points.iter().enumerate() {
        let occurrence = points[..index].iter().filter(|p| *p == point).count();
        let (a, older) = staged().await;
        let before = stores_and_journal(&a);
        let old_baseline = a.entry("s1").unwrap().baseline;
        let crash = Plan::at(point, occurrence, Mode::Crash);
        assert!(
            stopped_at(
                &crash,
                a.restore("activate", RESTORE_THIRD, Some(ARCHIVED), &["s1"])
            )
            .await
            .is_none(),
            "{point}#{occurrence}"
        );
        let recorded = a.entry("s1").unwrap().baseline;
        let a = reboot_machine(a, true).await;
        if point == "activate undo image written" {
            assert_eq!(
                a.moving("s1"),
                Some((RESTORE_THIRD.into(), MovingState::Staged))
            );
            assert_eq!(a.gate("s1"), Err(SESSION_MOVING));
            assert_eq!(recorded, old_baseline);
            assert_eq!(stores_and_journal(&a), before);
        } else {
            assert_eq!(a.status(RESTORE_THIRD).await, "activated", "{point}");
            assert_eq!(a.gate("s1"), Ok(()), "{point}");
            assert_eq!(recorded.as_deref(), Some(older.as_str()), "{point}");
            assert_eq!(a.entry("s1").unwrap().baseline, recorded, "{point}");
            assert_eq!(a.marked_fingerprint("s1"), older, "{point}");
            assert_eq!(
                count(
                    &a.conn(),
                    "SELECT count(*) FROM memory_publications WHERE publication_id='pub-s1-later'"
                ),
                0
            );
            for table in NOT_MOVED
                .iter()
                .filter(|table| matches!(table.install, Install::DeletedOnOtherLineage(..)))
            {
                assert_eq!(
                    count(
                        &a.conn(),
                        &format!("SELECT count(*) FROM {} WHERE session_id='s1'", table.name)
                    ),
                    0,
                    "{point}: {}",
                    table.name
                );
            }
        }
        assert_eq!(
            a.restore("activate", RESTORE_THIRD, Some(ARCHIVED), &["s1"])
                .await
                .unwrap(),
            json!({}),
            "{point}"
        );
        assert_eq!(
            a.entry("s1").unwrap().baseline.as_deref(),
            Some(older.as_str()),
            "{point}"
        );
    }
}
