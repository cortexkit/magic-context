use super::*;
use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;
use crate::summary::payer;

#[tokio::test]
async fn no_writable_level_leaves_a_packless_project_send_for_the_project() {
    let (_dir, db) = store();
    let job = job();
    let runner = Runner::new(End::Completed);
    send_and_stop(&runner, &db, &job).await;
    // An older record may have no pack name. Pack matching alone cannot
    // distinguish it from a send made by a chat without a writable level.
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE memory_stage_attempts SET request_json = json_remove(request_json, '$.memoryPack')",
            [],
        )
    })
    .unwrap();
    let stops = Sessions::default();
    assert!(super::super::inherited_without_memory_level(
        &db,
        &job.session,
        job.from,
        None,
        &stops
    )
    .is_none());
    assert_eq!(states_of(&db), ["dispatched"]);
    assert!(matches!(
        inherited(&db, &job.session, job.from, None, None, None, &stops),
        Some(Inherited::Follow(_))
    ));
}

#[tokio::test]
async fn memory_enabled_without_an_owner_still_sends_a_fact_free_question() {
    let mut job = job();
    assert!(job.memory_enabled);
    let prompts = SummaryPrompts::for_context(job.memory_context.as_ref()).unwrap();
    let mut detached_digests = Vec::new();
    for (project, memory_enabled, extracts) in [
        (None, true, false),
        (None, false, false),
        (Some(PROJECT), true, true),
    ] {
        let (_dir, db) = store();
        job.project = project.map(str::to_owned);
        job.memory_enabled = memory_enabled;
        let runner = Runner::new(End::WithFact);
        let answer = run::run(&runner, Some(&db), &job).await.unwrap().unwrap();
        let sent = runner.sends.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let question = sent[0].1.prompt_text();
        assert_eq!(
            question.contains("<fact_extraction>disabled</fact_extraction>"),
            !extracts
        );
        assert_eq!(question.contains(prompts.turn_one.as_str()), extracts);
        let rows = records(&db);
        let saved = &rows[0].2;
        assert_eq!(saved["memoryEnabled"], extracts);
        if !extracts {
            detached_digests.push(saved["sendDigest"].as_str().unwrap().to_owned());
            let publication = answer.publication.unwrap();
            assert_eq!(publication.project, SUMMARY_ONLY_STAGE_KEY);
            assert!(publication.blocks.is_empty());
            assert!(publication.candidates.is_empty());
            assert!(answer.validated.facts.is_empty());
            assert!(answer.continuation.is_none());
        }
    }
    assert_eq!(detached_digests[0], detached_digests[1], "without an owner the effective question and validation do not change with the memory setting");
}

#[test]
fn a_missing_or_invalid_project_cannot_name_an_owned_first_turn() {
    let mut job = job();
    assert_eq!(job.first_turn_scope(), PROJECT);
    for project in [
        None,
        Some(""),
        Some("agent:reserved"),
        Some(SUMMARY_ONLY_STAGE_KEY),
    ] {
        job.project = project.map(str::to_owned);
        assert_eq!(job.first_turn_scope(), SUMMARY_ONLY_STAGE_KEY);
    }
}

#[tokio::test]
async fn summary_only_discards_unsolicited_facts_observations_and_primer_questions() {
    let mut job = job();
    // Keep the whole reply so lookahead pruning does not independently drop
    // the two side channels this test sends alongside the fact.
    job.emergency = true;
    // With the review of what is known about the person switched off, only the
    // observations go: facts and primer questions belong to the project.
    for (project, reviewed) in [
        (Some(PROJECT.to_owned()), true),
        (Some(PROJECT.to_owned()), false),
        (None, true),
    ] {
        let (_dir, db) = store();
        job.project = project;
        job.observes_person = reviewed;
        let owned = job.project.is_some();
        let runner = Runner::new(End::Completed);
        send_and_stop(&runner, &db, &job).await;
        let xml = mc_mock_runner::child::summarize(runner.sends.lock().unwrap()[0].1.prompt_text());
        let xml = xml.replace("</output>", "\
<facts><PROJECT_RULES>\n* [at_compartment=1 messages=2-2] Check the parser.\n</PROJECT_RULES></facts>
<user_observations><COMMUNICATION>\n* [at_compartment=1] Prefers brief replies.\n</COMMUNICATION></user_observations>
<primer_candidates><primer at_compartment=\"1\">What should be checked first?</primer></primer_candidates>
</output>");
        let mut reply = RunResult::new(RUN, states::COMPLETED);
        reply.final_message = Some(FinalMessage {
            ordinal: 1,
            mid: "answer".into(),
            text: mc_mock_runner::child::turn_one_reply(&xml),
        });
        *runner.catalog_result.lock().unwrap() = Some(reply);
        let follow = following(&db, &job).unwrap();
        let answer = run::run(&runner, Some(&db), &follow)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer.validated.facts.len(), usize::from(owned));
        assert_eq!(
            answer.validated.user_observations.len(),
            usize::from(owned && reviewed)
        );
        assert_eq!(answer.validated.primer_candidates.len(), usize::from(owned));
    }
}

#[test]
fn the_lab_cannot_open_summary_only_sends_as_a_project_backlog() {
    let (_dir, db) = store();
    let result = run::lab_store::snapshot(&db.path, SUMMARY_ONLY_STAGE_KEY, None, 1 << 20);
    assert!(matches!(result, Err(error) if error == "summary-only sends have no project backlog"));
}

#[tokio::test]
async fn resting_project_send_without_a_current_owner_does_not_file_a_publication() {
    let (_dir, db) = store();
    let mut job = job();
    job.memory_enabled = false;
    let runner = Runner::new(End::Completed);
    *runner.payer_scope_refusal.lock().unwrap() = Some(payer::ENDED);
    *runner.payer_unscoped_refusal.lock().unwrap() = Some("scope_owner_mismatch");
    assert!(matches!(
        run::run(&runner, Some(&db), &job).await,
        Err(SummaryError::Payer(payer::Exit::Unreachable { .. }))
    ));
    as_earlier_process(&db);
    job.project = None;
    *runner.payer_unscoped_refusal.lock().unwrap() = None;
    let follow = following(&db, &job).expect("the payer rest can read the original result");
    let answer = run::run(&runner, Some(&db), &follow)
        .await
        .unwrap()
        .unwrap();
    assert!(
        answer.publication.is_none(),
        "the project send is not a summary-only publication"
    );
    assert!(answer.continuation.is_none());
    publish(&db, &job, &answer);
    assert!(!db
        .compartments(&job.session.harness, &job.session.session)
        .unwrap()
        .is_empty());
    assert_eq!(states_of(&db), ["dispatched"]);
    assert_eq!(runner.sends(), 1);
}
