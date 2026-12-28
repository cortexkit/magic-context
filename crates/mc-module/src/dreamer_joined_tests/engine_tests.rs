use serde_json::json;

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn the_first_dreamer_round_starts_due_work_only_after_an_ordinary_start() {
    use cortexkit_restore::folder::{Handoff, Restored};

    mc_dreamer::dreamer::engine::tests::restart_tests::the_first_dreamer_round_starts_due_work_only_after_an_ordinary_start(
        |sessions| drop(crate::store::Store::open(sessions).unwrap()),
        |context, sessions, restored, now| {
            if restored {
                Restored::write(context.parent().unwrap(), &Handoff::new(crate::MODULE_ID, vec![]), 1).unwrap();
            }
            crate::restore::open_at_test(context, sessions, now).unwrap().0
        },
    ).await;
}

#[tokio::test]
async fn compress_cues_reports_written_cues_as_changes_without_undo_history() {
    mc_dreamer::dreamer::engine::tests::compress_cues_reports_written_cues_as_changes_without_undo_history(|path| Box::pin(async move {
        let app = crate::app_read::AppRead::new(None, Some(path));
        app.freeze_clock(Some(1700020002000)).await;
        let cue_only = app.read("dreamer.run", json!({"id": 1})).await.unwrap();
        let mixed = app.read("dreamer.run", json!({"id": 2})).await.unwrap();
        (cue_only, mixed)
    })).await;
}

#[tokio::test]
async fn an_applied_memory_task_wakes_its_project() {
    let test_bus = crate::bus::tests::TestBus::new();
    let (_dir, db, wakes, mut publisher) = crate::memory_changed::tests::watched(&test_bus);
    let floor = db
        .with_connection(|conn| crate::memory_changed::revision(conn))
        .unwrap();
    let project = mc_dreamer::dreamer::engine::tests::apply_journaling_task(db.clone()).await;
    let sent = publisher.round(&db, wakes.take()).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0].owner,
        crate::memory_changed::Owner::of("project", project).unwrap()
    );
    assert!(sent[0].revision > floor);
    assert_eq!(
        test_bus.notices()[0].0,
        format!("project:{project}:{}", sent[0].revision)
    );
}
