use crate::child_scopes::{tests::Recorder, ChildScopes};
use crate::client::Child;
use crate::summary::follow::tests::*;
use crate::summary::run::{self, SummaryError};
use crate::summary::two_pass::turn_two;
use crate::transport::SubcRunnerClient;
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_llm_runner::{
    run::states,
    send::{SendReply, SendRequest},
};
use std::sync::{Arc, Mutex};

#[tokio::test(start_paused = true)]
async fn turn_two_after_restart_sends_with_the_first_turns_scope() {
    use subc_protocol::scope::ScopeSelector;

    let (dir, db) = store();
    let root = dir.path().to_str().unwrap().to_owned();
    let mut job = job();
    job.project_root = Some(root.clone());
    job.payer = crate::client::Payer::Project(PROJECT.into());
    let runner = Runner::new(End::WithFact);
    // The runner keeps the child's identity and the scope stamped when it was
    // created. Only ck-mc's transport and registered scopes restart.
    let binding = Arc::new(Mutex::new(None::<(SessionRef, ScopeSelector)>));
    let fresh_transport = || {
        let scopes = Arc::new(ChildScopes::open(crate::MODULE_ID, &db.path).unwrap());
        let published = Arc::new(Recorder::default());
        scopes.set_publisher(published.clone());
        let mut transport = SubcRunnerClient::new(dir.path().join("connection.json"), scopes);
        let binding = binding.clone();
        transport.test_runner_send = Some(Box::new(move |session, scope| {
            let stamp = scope.filter(|scope| {
                published.syncs.lock().unwrap().last().is_some_and(|sync| {
                    sync.1.iter().any(|record| {
                        record.scope_ref == scope.scope_ref
                            && Some(record.scope_epoch) == scope.scope_epoch
                    })
                })
            });
            let mut binding = binding.lock().unwrap();
            if let Some((child, expected)) = binding.as_ref() {
                assert_eq!(session, child, "turn two must reuse the first turn's child");
                if stamp.as_ref() != Some(expected) {
                    return Err(subc_protocol::ErrorBody::new(
                        "scope_owner_mismatch",
                        format!(
                            "this session is scoped to 'reserved:{}' (ref '{}') and accepts sends only from that owner over a route stamped with the same scope",
                            crate::MODULE_ID,
                            expected.scope_ref,
                        ),
                    ));
                }
            } else {
                assert!(
                    published
                        .syncs
                        .lock()
                        .unwrap()
                        .last()
                        .unwrap()
                        .1
                        .iter()
                        .any(|scope| {
                            scope.project_id.as_deref() == Some(PROJECT)
                                && stamp
                                    .as_ref()
                                    .is_some_and(|stamp| stamp.scope_ref == scope.scope_ref)
                        }),
                    "the original child was project-billed"
                );
                *binding = Some((session.clone(), stamp.expect("scoped first send")));
            }
            Ok(SendReply::new(states::ACTIVE))
        }));
        let transport = Arc::new(transport);
        let hooked: SendHook = Arc::new(move |child: Child, request: SendRequest| {
            let transport = transport.clone();
            Box::pin(async move {
                crate::client::RunnerClient::send_child(&*transport, &child, request).await
            })
        });
        hooked
    };
    *runner.send_transport.lock().unwrap() = Some(fresh_transport());
    send_and_stop(&runner, &db, &job).await;
    *runner.send_transport.lock().unwrap() = Some(fresh_transport());

    // Setup can give the same parent a different payer while we were away.
    job.payer = crate::client::Payer::Project("pj-later".into());
    let request = following(&db, &job).unwrap();
    let summarized = run::run(&runner, Some(&db), &request)
        .await
        .unwrap()
        .expect("the first turn is followed after restart");
    publish(&db, &job, &summarized);
    let continuation = summarized.continuation.expect("a second turn");
    assert_eq!(
        continuation.child.payer,
        crate::client::Payer::Project(PROJECT.into())
    );
    let second = turn_two::Job {
        owner: job.session.clone(),
        project: PROJECT.into(),
        project_root: Some(root),
        continuation,
        memory_enabled: true,
        auto_promote: true,
        embedding: None,
        authority: None,
        agent_id: None,
    };
    assert_eq!(
        turn_two::run(&runner, &db, &second).await,
        turn_two::Outcome::Resolved
    );
    assert_eq!(runner.sends(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_followed_run_refused_for_its_spending_placement_stops_and_books_the_hold() {
    use crate::summary::placement_tests::{
        run_result as broca_result, run_status as broca_status, thalamus_run_result,
        thalamus_run_status,
    };

    for source in [
        "broca placement",
        "broca resumed",
        "thalamus first-question",
        "thalamus after-a-pause",
    ] {
        // Through `run.status` on first read after the restart.
        {
            let (_dir, db) = store();
            let runner = Runner::new(End::Completed);
            let job = job();
            send_and_stop(&runner, &db, &job).await;
            let status = match source {
                "broca placement" => broca_status("placement"),
                "broca resumed" => broca_status("resumed"),
                "thalamus first-question" => thalamus_run_status("first-question"),
                _ => thalamus_run_status("after-a-pause"),
            };
            *runner.status_sample.lock().unwrap() = Some(status);
            let request = following(&db, &job).expect("the record is followed");
            let error = run::run(&runner, Some(&db), &request)
                .await
                .expect_err("a placement refusal is never a fresh summary");
            assert!(
                matches!(&error, SummaryError::NeverRan(wait) if wait.is_placement_changed()),
                "{source} run.status: {error:?}"
            );
            assert_eq!(runner.sends(), 1, "{source}: sends nothing again");
            assert_eq!(
                *runner.selects.lock().unwrap(),
                1,
                "{source}: picks no route"
            );
            assert!(
                runner.reports().is_empty(),
                "{source}: reports nothing against route"
            );
            assert_eq!(
                states_of(&db),
                ["superseded"],
                "{source}: old record closed"
            );
        }

        // Through `run.result` once the run is followed, after status says active.
        {
            let (_dir, db) = store();
            let runner = Runner::new(End::Completed);
            let job = job();
            send_and_stop(&runner, &db, &job).await;
            let mut result = match source {
                "broca placement" => broca_result("placement"),
                "broca resumed" => broca_result("resumed"),
                "thalamus first-question" => thalamus_run_result("first-question"),
                _ => thalamus_run_result("after-a-pause"),
            };
            result.run_id = RUN.into();
            *runner.catalog_result.lock().unwrap() = Some(result);
            *runner.status_state.lock().unwrap() = Some(states::ACTIVE);
            let request = following(&db, &job).expect("the record is followed");
            let error = run::run(&runner, Some(&db), &request)
                .await
                .expect_err("a placement refusal is never a fresh summary");
            assert!(
                matches!(&error, SummaryError::NeverRan(wait) if wait.is_placement_changed()),
                "{source} run.result: {error:?}"
            );
            assert_eq!(runner.sends(), 1, "{source}: sends nothing again");
            assert_eq!(
                *runner.selects.lock().unwrap(),
                1,
                "{source}: picks no route"
            );
            assert!(
                runner.reports().is_empty(),
                "{source}: reports nothing against route"
            );
            assert_eq!(
                states_of(&db),
                ["superseded"],
                "{source}: old record closed"
            );
        }
    }
}
