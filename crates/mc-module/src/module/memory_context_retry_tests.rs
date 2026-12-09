use std::sync::atomic::AtomicUsize;

use super::memory_context_recording::{Fixture, Reply};
use super::*;

fn store<C>(module: &Module<C>) -> &Store {
    module.inner.store.as_deref().unwrap()
}

fn meter<C>(module: &Module<C>) -> Arc<AtomicUsize> {
    let writes = Arc::new(AtomicUsize::new(0));
    store(module).count_memory_context_writes(writes.clone());
    writes
}

#[tokio::test(start_paused = true)]
async fn unavailable_retries_each_setup_without_rewriting_the_same_refusal() {
    let fixture = Fixture::new(Reply::Unavailable);
    let module = fixture.start();
    let statements = meter(&module);
    fixture.setup(&module).await;
    let row = fixture.row();
    let context = store(&module)
        .memory_context(&fixture.route.session)
        .unwrap();
    assert_eq!(context.profile.state, "unavailable");
    assert_eq!(statements.load(Ordering::Relaxed), 1);
    let refused = fixture.write(&module).await.unwrap_err();
    assert!(
        matches!(&refused, ModuleError::Tool(message) if message.contains("not on this computer"))
    );

    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (2, 1));
    assert_eq!(fixture.row(), row);
    assert_eq!(statements.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.write(&module).await.unwrap_err(), refused);

    fixture.reply(Reply::Compiled);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (3, 1));
    assert_eq!(statements.load(Ordering::Relaxed), 2);
    assert_eq!(
        store(&module)
            .memory_context(&fixture.route.session)
            .unwrap()
            .profile
            .state,
        "resolved"
    );
    assert!(fixture.write(&module).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn memory_calls_retry_once_per_minute_and_use_a_recovered_pack() {
    let fixture = Fixture::new(Reply::Unavailable);
    let module = fixture.start();
    assert!(fixture.write(&module).await.is_err());
    assert_eq!(fixture.reads(), (1, 1));
    fixture.reply(Reply::Compiled);
    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(fixture.write(&module).await.is_err());
    assert_eq!(fixture.reads(), (1, 1));
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(fixture.write(&module).await.is_ok());
    assert_eq!(fixture.reads(), (2, 1));
    assert!(!store(&module)
        .memory_context(&fixture.route.session)
        .unwrap()
        .needs_resolve());
}

#[tokio::test(start_paused = true)]
async fn incomplete_retries_keep_each_provisional_row_and_its_behavior() {
    for (first, state, marker) in [
        (Reply::Unavailable, "unavailable", false),
        (Reply::ProjectMissing, "entorhinal_not_answering", false),
        (Reply::SessionBusy, "resolved", true),
    ] {
        let fixture = Fixture::new(first);
        let module = fixture.start();
        let statements = meter(&module);
        fixture.setup(&module).await;
        let row = fixture.row();
        let context = store(&module)
            .memory_context(&fixture.route.session)
            .unwrap();
        assert_eq!(context.profile.state, state, "{first:?}");
        assert_eq!(context.session_read_incomplete, marker, "{first:?}");
        assert!(context.needs_resolve(), "{first:?}");
        for reads in [2, 3] {
            fixture.reply(Reply::ProjectMissing);
            fixture.setup(&module).await;
            assert_eq!(
                fixture.reads(),
                (reads, if marker { reads } else { 1 }),
                "{first:?}"
            );
            assert_eq!(fixture.row(), row, "{first:?}");
            assert_eq!(statements.load(Ordering::Relaxed), 1);
            assert_eq!(
                fixture.write(&module).await.is_err(),
                matches!(first, Reply::Unavailable)
            );
        }

        // A successful folder read without a record restores the default.
        fixture.reply(Reply::NoPin);
        fixture.setup(&module).await;
        let agent_reads = if marker { 4 } else { 1 };
        assert_eq!(fixture.reads(), (4, agent_reads));
        let final_row = fixture.row();
        assert!(final_row.0 > row.0);
        assert_eq!(statements.load(Ordering::Relaxed), 2);
        assert!(!store(&module)
            .memory_context(&fixture.route.session)
            .unwrap()
            .needs_resolve());
        fixture.reply(Reply::Unavailable);
        fixture.setup(&module).await;
        assert!(fixture.write(&module).await.is_err());
        assert_eq!(fixture.reads(), (5, agent_reads), "{first:?}");
        assert_ne!(fixture.row(), final_row);
        assert_eq!(statements.load(Ordering::Relaxed), 3);
    }
}

#[tokio::test(start_paused = true)]
async fn restart_rereads_the_folder_but_not_its_answered_agent() {
    let fixture = Fixture::new(Reply::Unavailable);
    let module = fixture.start();
    fixture.setup(&module).await;
    let legacy_row = fixture.row();
    assert!(!legacy_row.1.contains("session_read_incomplete"));
    drop(module);

    let module = fixture.start();
    let statements = meter(&module);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (2, 1));
    assert_eq!(fixture.row(), legacy_row);
    assert_eq!(statements.load(Ordering::Relaxed), 0);
    fixture.reply(Reply::Compiled);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (3, 1));
    assert_eq!(statements.load(Ordering::Relaxed), 1);
    let final_row = fixture.row();
    drop(module);

    fixture.reply(Reply::Unavailable);
    let module = fixture.start();
    let statements = meter(&module);
    fixture.setup(&module).await;
    fixture.setup(&module).await;
    assert!(fixture.write(&module).await.is_err());
    assert_eq!(fixture.reads(), (5, 1));
    assert_ne!(fixture.row(), final_row);
    assert_eq!(statements.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn no_project_no_agent_and_the_gone_refusal_are_complete_answers() {
    for (reply, no_agent, expected) in [
        (Reply::NoProject, false, 1),
        (Reply::Gone, false, 1),
        (Reply::SessionBusy, true, 0),
    ] {
        let mut fixture = Fixture::new(reply);
        if no_agent {
            fixture.route.agent_id = None;
        }
        if matches!(reply, Reply::NoProject) {
            fixture.route.project = None;
        }
        let module = fixture.start();
        fixture.setup(&module).await;
        fixture.setup(&module).await;
        assert_eq!(fixture.reads(), (2, expected), "{reply:?}");
        let context = store(&module)
            .memory_context(&fixture.route.session)
            .unwrap();
        assert!(!context.needs_resolve(), "{reply:?}");
        assert_eq!(context.agent_gone, matches!(reply, Reply::Gone));
    }
}

#[tokio::test(start_paused = true)]
async fn a_successful_no_record_answer_does_not_read_again_at_a_tool_call() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (1, 1));
    fixture.setup(&module).await;
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(fixture.write(&module).await.is_ok());
    assert_eq!(fixture.reads(), (2, 1));
}

#[tokio::test(start_paused = true)]
async fn a_live_agent_id_change_reads_that_agents_context_once() {
    let mut fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let first = fixture.route.agent_id.clone().unwrap();
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (1, 1));
    let before = fixture.row();

    let second = "agent_0000000000000004".to_owned();
    fixture.route.agent_id = Some(second.clone());
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (2, 2));
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (3, 2));
    assert_eq!(fixture.agent_reads(), [first, second]);
    assert_eq!(
        fixture.row(),
        before,
        "identical outcomes don't rewrite the row"
    );
}

#[tokio::test(start_paused = true)]
async fn a_missing_agent_answer_remains_incomplete_when_the_folder_also_did_not_answer() {
    let fixture = Fixture::new(Reply::SessionBusy);
    let folder = fixture.route.workdir.as_deref().unwrap();
    fixture.folder_reply(folder, None);
    let module = fixture.start();
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (1, 1));
    let stored = store(&module)
        .memory_context(&fixture.route.session)
        .unwrap();
    assert_eq!(stored.profile.state, "entorhinal_not_answering");
    assert!(stored.session_read_incomplete);
    drop(module);

    fixture.clear_folder_reply(folder);
    fixture.reply(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (2, 2));
    let stored = store(&module)
        .memory_context(&fixture.route.session)
        .unwrap();
    assert!(!stored.session_read_incomplete);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (3, 2));
}

#[tokio::test(start_paused = true)]
async fn an_answered_unavailable_pin_replaces_an_incomplete_fallback_after_restart() {
    let fixture = Fixture::new(Reply::SessionBusy);
    let module = fixture.start();
    fixture.setup(&module).await;
    assert!(fixture.write(&module).await.is_ok());
    let fallback = fixture.row();
    assert!(fallback.1.contains("session_read_incomplete"));
    drop(module);

    fixture.reply(Reply::Unavailable);
    let module = fixture.start();
    let statements = meter(&module);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (2, 2));
    assert!(fixture.write(&module).await.is_err());
    let unavailable = fixture.row();
    assert!(unavailable.0 > fallback.0);
    assert!(!unavailable.1.contains("session_read_incomplete"));
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (3, 2));
    assert_eq!(fixture.row(), unavailable);
    assert_eq!(statements.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn replacing_a_provisional_context_makes_it_newest_for_project_app_reads() {
    let fixture = Fixture::new(Reply::Unavailable);
    let module = fixture.start();
    fixture.setup(&module).await;
    let store = store(&module);
    let key = &fixture.route.session;
    let context = store.memory_context(key).unwrap();
    let other = SessionRef::new("runner", "mock", "newer-at-first");
    store.keep_memory_context(&other, context);
    let keys = [key.clone(), other.clone()];
    assert_eq!(store.latest_memory_context(&keys).as_ref(), Some(&other));
    fixture.reply(Reply::Compiled);
    fixture.setup(&module).await;
    assert_eq!(store.latest_memory_context(&keys).as_ref(), Some(key));
}
