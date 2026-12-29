//! A harness switch's `wrapup.start` hands the view with the new summaries to
//! the runner before the wrap-up counts as finished, because a chat closed
//! for a switch sends no later request that would bring them into the prompt.

use super::*;
use crate::session::wrapup_switch::{SwitchWrapup, SwitchWrapupAnswer};
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::Role;

type Module = crate::module::Module<SummaryClient>;

/// A chat of 24 messages, far below every threshold, that never had a view.
async fn chat(mode: Mode) -> Fixture {
    let mut f = Fixture::new(mode).await;
    f.route.workdir = Some(f._dir.path().display().to_string());
    f
}

async fn switch(f: &Fixture, module: &Module) -> SwitchWrapup {
    match module.switch_wrapup(f.key()).await.unwrap() {
        SwitchWrapupAnswer::Done(done) => done,
        other => panic!("wrapup.start: {other:?}"),
    }
}

fn scheduled(total_messages: u64, fresh: bool) -> SwitchWrapup {
    SwitchWrapup::Scheduled {
        total_messages,
        fresh,
    }
}

fn nothing_to_do(mid: &str) -> SwitchWrapup {
    SwitchWrapup::NothingToDo {
        through_message_id: Some(mid.into()),
    }
}

/// A person's "Summarize history" that keeps no message.
async fn person(f: &Fixture, module: &Module) {
    let caller = subc_protocol::Principal::Reserved {
        module_id: "occipital".into(),
    };
    let request = wrapup::request(&f.original, Some(0));
    let body = serde_json::to_vec(&json!({"method":"commands.preview", "params":request})).unwrap();
    let preview: wire::Preview =
        serde_json::from_value(module.command_request(&caller, &body).await.unwrap()).unwrap();
    assert!(preview.available, "{preview:?}");
    let run = wire::ModuleRunRequest::new(request, preview.version, "person");
    let body = serde_json::to_vec(&json!({"method":"commands.run", "params":run})).unwrap();
    assert_eq!(
        module.command_request(&caller, &body).await.unwrap()["outcome"],
        "scheduled"
    );
}

fn offered(f: &Fixture) -> Vec<View> {
    f.trace.runner.offered.lock().unwrap().clone()
}

fn cut(view: &View) -> Option<&str> {
    view.edits.iter().find_map(|edit| match &edit.op {
        EditOp::Cut { through } => Some(through.as_str()),
        _ => None,
    })
}

fn shows_a_head(view: &View) -> bool {
    view.edits
        .iter()
        .any(|edit| matches!(&edit.op, EditOp::Insert { message, .. } if message.id == head::M0_ID))
}

/// Run `check` on the saved state at the moment the runner gets the next
/// view, and count that it ran.
fn at_handover(
    f: &Fixture,
    check: impl Fn(crate::store::Durable) + Send + 'static,
) -> Arc<std::sync::atomic::AtomicUsize> {
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (path, key, counted) = (f.store.path.clone(), f.key().clone(), ran.clone());
    *f.trace.runner.before_apply.lock().unwrap() = Some(Box::new(move || {
        let store = crate::store::Store::open(&path).unwrap();
        check(store.load(&key).unwrap());
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    ran
}

fn not_finished(saved: crate::store::Durable) {
    assert!(saved.wrapup_target.expect("the target is kept").switch);
    let status = serde_json::to_value(saved.summarizer_status).unwrap();
    assert!(status["wrapup"].is_object());
    assert!(status["wrapup"]["end"].is_null(), "{status}");
}

/// The runner applies its newest view, and the chat grows to `total`
/// messages, as a turn's notice reports.
async fn grow(f: &Fixture, module: &Module, total: u64) {
    grow_with(f, module, 1, total, |_| {}).await;
}

/// The same for the chat's notice number `seq`; `edit` changes each new
/// message.
async fn grow_with(f: &Fixture, module: &Module, seq: u64, total: u64, edit: impl Fn(&mut Entry)) {
    let applied = offered(f).last().cloned();
    let entries: Vec<Entry> = {
        let mut held = f.trace.runner.entries.lock().unwrap();
        for ordinal in held.len() as u64 + 1..=total {
            let mut entry = held[1].clone();
            entry.ordinal = ordinal;
            entry.mid = format!("m{ordinal}");
            edit(&mut entry);
            held.push(entry);
        }
        held.clone()
    };
    *f.trace.runner.applied.lock().unwrap() = applied.clone().map(|view| {
        let mut answer = AppliedViewAnswer::new();
        answer.view = Some(view);
        answer
    });
    let mut notice = NoticeRequest::new(seq, conditions_of(&f.setup));
    notice.newest = entries.last().map(cursor);
    notice.applied_view = applied.as_ref().map(View::applied);
    module.notice(f.key(), notice).unwrap();
    f.idle(module).await;
}

#[tokio::test(start_paused = true)]
async fn switch_view_reaches_a_chat_without_a_view_before_the_status_says_finished() {
    let f = chat(Mode::Publish).await;
    let module = f.start().await;
    assert!(offered(&f).is_empty(), "the chat starts without a view");
    let ran = at_handover(&f, not_finished);
    assert_eq!(switch(&f, &module).await, scheduled(24, true));
    f.idle(&module).await;
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    let views = offered(&f);
    assert_eq!(views.len(), 1);
    assert!(shows_a_head(&views[0]));
    // The message the request ends on is never cut.
    assert_eq!(cut(&views[0]), Some("m23"));
    let row = f.status(&module).await;
    assert_eq!(row["wrapup"]["ended"], "finished");
    assert_eq!(row["wrapup"]["through_message_id"], "m24");
    let saved = f.saved();
    assert!(saved.wrapup_target.is_none());
    assert!(!saved.summary_unshown);
    // The view shows everything, so a repeat hands nothing over.
    assert_eq!(switch(&f, &module).await, nothing_to_do("m24"));
    assert_eq!(offered(&f).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn switch_view_replaces_an_applied_view_that_cuts_earlier() {
    let f = chat(Mode::Publish).await;
    let module = f.start().await;
    switch(&f, &module).await;
    f.idle(&module).await;
    grow(&f, &module, 34).await;
    assert_eq!(offered(&f).len(), 1, "a quiet turn builds no view");
    let ran = at_handover(&f, not_finished);
    assert_eq!(switch(&f, &module).await, scheduled(10, true));
    f.idle(&module).await;
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    let views = offered(&f);
    assert_eq!(views.len(), 2);
    assert_eq!(cut(&views[0]), Some("m23"));
    assert_eq!(cut(&views[1]), Some("m33"));
    // A full rebuild: the new summary is in the baseline, not in the delta
    // after the old one.
    assert_eq!(
        f.saved().baseline.unwrap().through_sequence,
        1,
        "the baseline holds both summaries"
    );
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

#[tokio::test(start_paused = true)]
async fn switch_view_waits_for_no_run_when_everything_is_summarized_already() {
    let f = chat(Mode::Publish).await;
    let module = f.start().await;
    person(&f, &module).await;
    f.idle(&module).await;
    // A person's summaries wait for the next request that rewrites anyway.
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
    assert!(
        offered(&f).is_empty(),
        "a person's wrap-up handed a view over"
    );
    assert!(f.saved().summary_unshown);

    // The view is in the runner's hands when the answer arrives.
    assert_eq!(switch(&f, &module).await, nothing_to_do("m24"));
    let views = offered(&f);
    assert_eq!(views.len(), 1);
    assert_eq!(cut(&views[0]), Some("m23"));
    assert_eq!(f.sends().len(), 1, "no second summary run");
}

#[tokio::test(start_paused = true)]
async fn switch_view_refused_ends_the_wrapup_and_leaves_the_summaries_waiting() {
    let f = chat(Mode::Publish).await;
    let module = f.start().await;
    *f.trace.runner.refuse.lock().unwrap() = true;
    switch(&f, &module).await;
    f.idle(&module).await;
    assert_eq!(offered(&f).len(), 1, "a refused view is not offered again");
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
    let saved = f.saved();
    assert!(saved.unconfirmed.is_empty());
    assert!(saved.baseline.is_none());
    assert_eq!(saved.cut, None);
    assert!(
        saved.summary_unshown,
        "the next request may still show them"
    );

    // The next request that rewrites the prompt shows them, as today.
    *f.trace.runner.refuse.lock().unwrap() = false;
    grow(&f, &module, 25).await;
    assert_eq!(offered(&f).len(), 1);
    let ride = RideRequest::new(vec![RideCause::ModelChange], 1_000, conditions_of(&f.setup));
    let cortexkit_role_compaction::ride::RideAnswer::View { view } =
        module.ride(f.key(), ride).await.unwrap()
    else {
        panic!("the ride brought no view");
    };
    // m25 came since, so the message the summary ends on can be cut now.
    assert_eq!(cut(&view), Some("m24"));
}

#[tokio::test(start_paused = true)]
async fn switch_view_without_an_answer_ends_the_wrapup_and_stays_handed_over() {
    let f = chat(Mode::Publish).await;
    let module = f.start().await;
    *f.trace.runner.lose_apply_answers.lock().unwrap() = 1;
    switch(&f, &module).await;
    f.idle(&module).await;
    assert_eq!(offered(&f).len(), 1);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
    let saved = f.saved();
    assert_eq!(saved.unconfirmed.len(), 1);
    assert_eq!(saved.unconfirmed[0].view, offered(&f)[0]);
}

/// Stop the module after the last summary was stored and before anything was
/// saved about it: the target, with its mark, is still the saved one.
async fn stopped_before_the_view(f: &Fixture) -> crate::store::Durable {
    let module = f.start().await;
    assert_eq!(switch(f, &module).await, scheduled(24, true));
    f.script.result_entered.notified().await;
    let checkpoint = f.saved();
    assert!(checkpoint.wrapup_target.as_ref().unwrap().switch);
    f.script.result_release.add_permits(1);
    f.idle(&module).await;
    assert_eq!(offered(f).len(), 1);
    drop(module);
    f.store.save(f.key(), &checkpoint).unwrap();
    f.trace.runner.offered.lock().unwrap().clear();
    checkpoint
}

#[tokio::test(start_paused = true)]
async fn switch_view_checkpoints_marks_before_handover_and_can_save_them_on_retry() {
    for (failure, expected) in [
        ("none", vec!["marks", "view", "finished"]),
        ("outside_view", vec!["view"]),
        ("all", vec![]),
    ] {
        let f = chat(Mode::BlockedResult).await;
        stopped_before_the_view(&f).await;
        f.trace
            .runner
            .entries
            .lock()
            .unwrap()
            .extend([assistant_text(25, "marked"), text(26, "continue")]);
        let db = rusqlite::Connection::open(&f.store.path).unwrap();
        db.execute_batch(
            "CREATE TABLE switch_checkpoints (stage TEXT);
            CREATE TRIGGER record_switch_checkpoint AFTER UPDATE ON sessions BEGIN
              INSERT INTO switch_checkpoints VALUES (CASE
                WHEN json_extract(new.state, '$.wrapup_target') IS NULL THEN 'finished'
                WHEN json_extract(new.state, '$.unconfirmed[0]') IS NOT NULL THEN 'view'
                ELSE 'marks' END);
            END;",
        )
        .unwrap();
        let refuse = match failure {
            "outside_view" => {
                "json_extract(new.state, '$.unconfirmed[0]') IS NULL
                OR json_extract(new.state, '$.wrapup_target') IS NULL"
            }
            "all" => "1",
            _ => "0",
        };
        db.execute_batch(&format!(
            "CREATE TRIGGER refuse_switch_checkpoint BEFORE UPDATE ON sessions
            WHEN {refuse} BEGIN SELECT RAISE(ABORT, 'fixture'); END;"
        ))
        .unwrap();
        let module = f.new_module();
        let reply = module
            .tool(&f.route, "ctx_reduce", json!({"drop":"25"}))
            .await;
        if failure == "all" {
            assert!(
                matches!(reply, Err(crate::module::ModuleError::Tool(message)) if message.contains("The marks were not saved"))
            );
            assert!(offered(&f).is_empty());
            assert!(f.saved().queued.is_empty());
        } else {
            assert_eq!(reply.unwrap(), "1 tag stamped.");
            assert_eq!(offered(&f).len(), 1);
            assert!(f.saved().unconfirmed[0]
                .before
                .queued
                .contains(&("marked".into(), "p".into())));
        }
        let mut rows = db
            .prepare("SELECT stage FROM switch_checkpoints ORDER BY rowid")
            .unwrap();
        let stages: Vec<String> = rows
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(stages, expected, "checkpoint order for {failure}");
    }
}

#[tokio::test(start_paused = true)]
async fn switch_view_survives_a_restart_between_the_last_summary_and_the_view() {
    let f = chat(Mode::BlockedResult).await;
    stopped_before_the_view(&f).await;
    let ran = at_handover(&f, not_finished);
    let module = f.new_module();
    assert!(f.status(&module).await["wrapup"].get("ended").is_none());
    module.resume_saved_wrapups().await;
    f.idle(&module).await;
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    let views = offered(&f);
    assert_eq!(views.len(), 1);
    assert_eq!(cut(&views[0]), Some("m23"));
    let row = f.status(&module).await;
    assert_eq!(row["wrapup"]["ended"], "finished");
    assert_eq!(row["wrapup"]["through_message_id"], "m24");
    assert_eq!(f.sends().len(), 1, "no second summary run");
}

/// After the restart the runner can't be read at first. The wrap-up doesn't
/// count as finished meanwhile, and its retry timer hands the view over.
#[tokio::test(start_paused = true)]
async fn switch_view_after_a_restart_is_tried_again_while_the_runner_cannot_be_read() {
    let f = chat(Mode::BlockedResult).await;
    stopped_before_the_view(&f).await;
    f.trace
        .runner
        .pages
        .lock()
        .unwrap()
        .extend((0..8).map(|_| Err(ClientError::unanswered("fixture transcript unavailable"))));
    let module = f.new_module();
    TEST_CLOCK
        .scope((EPOCH, f.script.at), module.resume_saved_wrapups())
        .await;
    f.idle(&module).await;
    assert!(offered(&f).is_empty());
    assert!(f.status(&module).await["wrapup"].get("ended").is_none());
    f.trace.runner.pages.lock().unwrap().clear();
    f.at(&module, f.script.at_ms() + MS_PER_MINUTE).await;
    f.idle(&module).await;
    assert_eq!(offered(&f).len(), 1);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

/// A restart after the runner took the view and before that was saved: the
/// view is offered again, not built anew, and the wrap-up ends.
#[tokio::test(start_paused = true)]
async fn switch_view_handed_over_before_a_restart_is_offered_again() {
    let f = chat(Mode::Publish).await;
    let module = f.start().await;
    let at_apply = Arc::new(Mutex::new(None));
    let kept = at_apply.clone();
    at_handover(&f, move |saved| *kept.lock().unwrap() = Some(saved));
    switch(&f, &module).await;
    f.idle(&module).await;
    drop(module);
    let checkpoint = at_apply.lock().unwrap().take().unwrap();
    assert_eq!(checkpoint.unconfirmed.len(), 1);
    f.store.save(f.key(), &checkpoint).unwrap();
    let module = f.new_module();
    module.resume_saved_wrapups().await;
    f.idle(&module).await;
    let views = offered(&f);
    assert_eq!(views.len(), 2);
    assert_eq!(views[0], views[1]);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

/// A person's wrap-up is running toward the same message when the switch
/// asks: it goes on, and its view is handed over.
#[tokio::test(start_paused = true)]
async fn switch_view_follows_a_persons_wrapup_the_switch_takes_over() {
    let f = chat(Mode::BlockedResult).await;
    let module = f.start().await;
    person(&f, &module).await;
    f.script.result_entered.notified().await;
    assert!(!f.saved().wrapup_target.unwrap().switch);
    assert_eq!(switch(&f, &module).await, scheduled(24, false));
    assert!(
        f.saved().wrapup_target.unwrap().switch,
        "the mark is saved before the answer"
    );
    f.script.result_release.add_permits(1);
    f.idle(&module).await;
    assert_eq!(offered(&f).len(), 1);
    assert_eq!(f.sends().len(), 1);
    assert_eq!(f.status(&module).await["wrapup"]["ended"], "finished");
}

/// A chat restored without a Setup knows its memories only from the memory
/// context the module saved: the new head must not lose them.
#[tokio::test(start_paused = true)]
async fn switch_view_of_a_restored_chat_loads_its_memory_context_first() {
    let f = chat(Mode::BlockedResult).await;
    stopped_before_the_view(&f).await;
    // The checkpoint keeps the context in its own column.
    let mut context = crate::memory_profile::visibility_tests::coding_context();
    context.workspace_id = Some("workspace-1".into());
    assert!(f.store.write_project_context(f.key(), &context));
    ContextDb::open(&f.db)
        .unwrap()
        .with_connection(|conn| conn.execute(
            "INSERT INTO memories(level, owner_id, category, origin_category, content, status, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES ('workspace', 'workspace-1', 'swe:architecture', 'ARCHITECTURE', 'The workspace deploys on Fridays.', 'active', 'hash1', 1, 1, 1, 1)",
            [],
        ))
        .unwrap();
    let module = f.new_module();
    module.resume_saved_wrapups().await;
    f.idle(&module).await;
    let views = offered(&f);
    assert_eq!(views.len(), 1);
    assert!(
        inserts(&views[0], "deploys on Fridays"),
        "{:?}",
        views[0].edits
    );
}

/// The chat of an agent that heads a workspace and works in no project, with
/// one memory of its own.
async fn workspace_agents_chat(mode: Mode) -> Fixture {
    let mut f = chat(mode).await;
    let agent = "agent_0000000000000002";
    f.route.project = None;
    f.route.agent_id = Some(agent.into());
    *f.trace.fleet.lock().unwrap() = Some(json!({"result":{"agents":[{
        "agentId":agent, "role":"workspace_head", "workspace":{"id":"workspace-1"}
    }]}}));
    ContextDb::open(&f.db)
        .unwrap()
        .with_connection(|conn| conn.execute(
            "INSERT INTO memories(level, owner_id, category, origin_category, content, status, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES ('agent', ?1, 'swe:architecture', 'ARCHITECTURE', 'The agent reviews deployments.', 'active', 'agent-rule', 1, 1, 1, 1)",
            [agent],
        ))
        .unwrap();
    f
}

fn inserts(view: &View, text: &str) -> bool {
    view.edits.iter().any(|edit| {
        matches!(&edit.op, EditOp::Insert { message, .. } if message.texts.iter().any(|t| t.contains(text)))
    })
}

#[tokio::test(start_paused = true)]
async fn switch_view_keeps_the_live_workspace_heads_memory_without_rereading_placement() {
    use std::sync::atomic::Ordering::Relaxed;

    let f = workspace_agents_chat(Mode::Publish).await;
    let module = f.start().await;
    let reads = f.trace.fleet_reads.load(Relaxed);
    assert_eq!(reads, 1, "Setup learns the chat's workspace placement");
    // A transient fleet outage must not replace the live placement with no owner.
    *f.trace.fleet.lock().unwrap() = None;

    assert_eq!(switch(&f, &module).await, scheduled(24, true));
    f.idle(&module).await;

    let views = offered(&f);
    let newest = views.last().expect("the runner got the wrap-up view");
    assert_eq!(cut(newest), Some("m23"));
    assert!(
        inserts(newest, "The agent reviews deployments."),
        "the wrap-up view lost the agent's memory: {:?}",
        newest.edits
    );
    assert_eq!(f.trace.fleet_reads.load(Relaxed), reads);
}

/// Where the agent belongs could not be read at the chat's Setup, so the chat
/// lives without the agent's own memories. The view a switch waits for asks
/// again, because the chat goes on elsewhere with what that view shows.
#[tokio::test(start_paused = true)]
async fn switch_view_asks_again_for_the_agents_memories_a_setup_could_not_read() {
    let f = workspace_agents_chat(Mode::Publish).await;
    let fleet = f.trace.fleet.lock().unwrap().take();
    let module = f.start().await;
    *f.trace.fleet.lock().unwrap() = fleet;

    assert_eq!(switch(&f, &module).await, scheduled(24, true));
    f.idle(&module).await;

    let views = offered(&f);
    let newest = views.last().expect("the runner got the wrap-up view");
    assert_eq!(cut(newest), Some("m23"));
    assert!(
        inserts(newest, "The agent reviews deployments."),
        "{:?}",
        newest.edits
    );
}

/// An answer that only says "sent", which the summarizer never sees.
fn says_sent(entry: &mut Entry) {
    entry.role = Role::Assistant;
    entry.parts = vec![Part::new(
        format!("{}-sent", entry.mid),
        PartBody::Text {
            text: "sent".into(),
        },
    )];
}

#[tokio::test(start_paused = true)]
async fn a_wrapup_ends_at_the_newest_summary_when_nothing_after_it_can_be_summarized() {
    for by_person in [false, true] {
        let f = chat(Mode::Publish).await;
        let module = f.start().await;
        switch(&f, &module).await;
        f.idle(&module).await;
        let (sends, views) = (f.sends().len(), offered(&f).len());
        grow_with(&f, &module, 1, 26, says_sent).await;

        let ran = at_handover(&f, not_finished);
        if by_person {
            person(&f, &module).await;
        } else {
            assert_eq!(switch(&f, &module).await, scheduled(2, true));
        }
        f.idle(&module).await;

        let row = f.status(&module).await;
        assert_eq!(row["wrapup"]["ended"], "finished", "{row}");
        assert_eq!(row["wrapup"]["through_message_id"], "m24");
        assert_eq!(row["state"], "idle", "{row}");
        assert_eq!(f.sends().len(), sends, "no model is asked for nothing");
        let saved = f.saved();
        assert!(saved.wrapup_target.is_none());
        assert!(saved.wrapup_retry.is_none(), "nothing is tried again");
        // The first view could not cut m24, on which its request ended. A
        // switch hands over the later cut before the wrap-up counts as
        // finished; a person's wrap-up leaves that to the next rebuild.
        let handed_over = usize::from(!by_person);
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), handed_over);
        assert_eq!(offered(&f).len(), views + handed_over);
        if !by_person {
            assert_eq!(cut(offered(&f).last().unwrap()), Some("m24"));
        }

        // The next real message is summarized with the ones left out before.
        grow_with(&f, &module, 2, 27, |_| {}).await;
        assert_eq!(switch(&f, &module).await, scheduled(3, true));
        f.idle(&module).await;
        assert_eq!(f.sends().len(), sends + 1);
        assert_eq!(
            f.status(&module).await["wrapup"]["through_message_id"],
            "m27"
        );
    }
}
