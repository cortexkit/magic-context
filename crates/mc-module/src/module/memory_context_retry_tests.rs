use std::sync::atomic::AtomicUsize;

use super::memory_context_recording::{Fixture, Reply, PROJECT};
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
    assert_eq!(fixture.reads(), (2, 2));
    assert_eq!(fixture.row(), row);
    assert_eq!(statements.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.write(&module).await.unwrap_err(), refused);

    fixture.reply(Reply::Compiled);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (3, 3));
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
    assert_eq!(fixture.reads(), (2, 2));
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
        for (reads, failed) in [(2, Reply::ProjectMissing), (3, Reply::SessionBusy)] {
            fixture.reply(failed);
            fixture.setup(&module).await;
            assert_eq!(fixture.reads(), (reads, reads), "{first:?} then {failed:?}");
            assert_eq!(fixture.row(), row, "{first:?} then {failed:?}");
            assert_eq!(statements.load(Ordering::Relaxed), 1);
            assert_eq!(
                fixture.write(&module).await.is_err(),
                matches!(first, Reply::Unavailable)
            );
        }

        // A successful no-pin answer is complete; its default will not be
        // displaced by a different answer on later calls.
        fixture.reply(Reply::NoPin);
        fixture.setup(&module).await;
        assert_eq!(fixture.reads(), (4, 4));
        let final_row = fixture.row();
        assert!(final_row.0 > row.0);
        assert_eq!(statements.load(Ordering::Relaxed), 2);
        assert!(!store(&module)
            .memory_context(&fixture.route.session)
            .unwrap()
            .needs_resolve());
        fixture.reply(Reply::Unavailable);
        fixture.setup(&module).await;
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(fixture.write(&module).await.is_ok());
        assert_eq!(fixture.reads().1, 4, "{first:?}");
        assert_eq!(fixture.row(), final_row);
        assert_eq!(statements.load(Ordering::Relaxed), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_stored_unavailable_row_is_retried_after_restart_but_a_final_row_is_not() {
    let fixture = Fixture::new(Reply::Unavailable);
    let module = fixture.start();
    fixture.setup(&module).await;
    let legacy_row = fixture.row();
    assert!(!legacy_row.1.contains("session_read_incomplete"));
    drop(module);

    let module = fixture.start();
    let statements = meter(&module);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (2, 2));
    assert_eq!(fixture.row(), legacy_row);
    assert_eq!(statements.load(Ordering::Relaxed), 0);
    fixture.reply(Reply::Compiled);
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (3, 3));
    assert_eq!(statements.load(Ordering::Relaxed), 1);
    let final_row = fixture.row();
    drop(module);

    fixture.reply(Reply::Unavailable);
    let module = fixture.start();
    let statements = meter(&module);
    fixture.setup(&module).await;
    fixture.setup(&module).await;
    assert!(fixture.write(&module).await.is_ok());
    assert_eq!(fixture.reads().1, 3);
    assert_eq!(fixture.row(), final_row);
    assert_eq!(statements.load(Ordering::Relaxed), 0);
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
        let module = fixture.start();
        fixture.setup(&module).await;
        fixture.setup(&module).await;
        assert_eq!(fixture.reads().1, expected, "{reply:?}");
        let context = store(&module)
            .memory_context(&fixture.route.session)
            .unwrap();
        assert!(!context.needs_resolve(), "{reply:?}");
        assert_eq!(context.agent_gone, matches!(reply, Reply::Gone));
    }
}

#[tokio::test(start_paused = true)]
async fn a_successful_no_pin_answer_does_not_read_the_session_again() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    assert_eq!(fixture.reads(), (1, 1));
    fixture.setup(&module).await;
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(fixture.write(&module).await.is_ok());
    assert_eq!(fixture.reads().1, 1);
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
    assert_eq!(fixture.reads(), (3, 3));
    assert_eq!(fixture.row(), unavailable);
    assert_eq!(statements.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn replacing_a_provisional_context_makes_it_newest_and_nightly_work_resumes() {
    let fixture = Fixture::new(Reply::Unavailable);
    let module = fixture.start();
    fixture.setup(&module).await;
    let store = store(&module);
    let db = module.context_store().unwrap();
    let key = &fixture.route.session;
    let context = store.memory_context(key).unwrap();
    let other = SessionRef::new("runner", "mock", "newer-at-first");
    store.keep_memory_context(&other, context);
    module
        .inner
        .session_projects
        .lock()
        .unwrap()
        .insert(other.clone(), fixture.route.project.clone().unwrap());

    let engine = crate::dreamer::engine::Engine::new("this", crate::dreamer::tasks());
    let settings = crate::dreamer::engine::Settings::default();
    let see_project = |expected: &SessionRef| {
        let projects = module.projects_with_a_session();
        let [(project, root, session)] = projects.as_slice() else {
            panic!("{projects:?}")
        };
        assert_eq!(session, expected);
        engine.see_project_context(
            db,
            project,
            root,
            store.memory_context(session).as_ref(),
            &settings,
            now_ms(),
        );
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM dream_schedules WHERE level = 'project' AND owner_id = ?1",
                [PROJECT],
                |row| row.get::<_, i64>(0),
            )
        })
        .unwrap()
    };
    assert_eq!(see_project(&other), 0);
    fixture.reply(Reply::Compiled);
    fixture.setup(&module).await;
    assert!(see_project(key) > 0);
}
