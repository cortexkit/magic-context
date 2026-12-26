//! A job that panics costs its chat that job, not the chat: the next Setup
//! starts from the stored state, and a summary run that panicked has ended.

use super::*;

/// A notice whose newest message the worker has to read from the runner.
fn unread_notice(f: &Fixture, seq: u64) -> NoticeRequest {
    let mut conditions = f.conditions.clone();
    conditions.statement_seq = Some(seq + 1);
    let mut notice = NoticeRequest::new(seq, conditions);
    notice.newest = f.client().entries.lock().unwrap().last().map(cursor);
    notice
}

/// Put a slot in `f`'s place whose worker is gone.
fn lose_worker(f: &Fixture) {
    let (gone, _) = mpsc::unbounded_channel();
    let mut workers = f.module.inner.workers.lock().unwrap();
    workers.insert(f.key().clone(), Slot::Running(gone.into()));
}

#[tokio::test(start_paused = true)]
async fn a_chat_whose_job_panicked_is_set_up_again_from_its_stored_state() {
    let f = Fixture::new("worker", true).await;
    f.module
        .tool(&f.route, "ctx_reduce", json!({"drop": "2"}))
        .await
        .unwrap();
    f.module.idle_foreground(f.key()).await.unwrap();
    f.client().entries.lock().unwrap().push(text(5, "e"));
    *f.client().panics_in.lock().unwrap() = "read";
    let mut log = crate::test_log::capture();
    assert_eq!(
        f.module.notice(f.key(), unread_notice(&f, 1)),
        Ok(NoticeAnswer::Received)
    );
    assert!(f.module.idle_foreground(f.key()).await.is_err());
    log.stop();
    *f.client().panics_in.lock().unwrap() = "";
    let log = log.text();
    let panicked: Vec<_> = log
        .lines()
        .filter(|line| line.contains("a job panicked"))
        .collect();
    assert_eq!(panicked.len(), 1, "{log}");
    assert!(panicked[0].contains("ERROR") && panicked[0].contains("job=notice"));
    assert!(!log.contains("the words of a chat"), "{log}");

    // A worker that never read the chat can't take its notices.
    assert_eq!(
        f.module.notice(f.key(), unread_notice(&f, 2)),
        Ok(NoticeAnswer::SetupRequired)
    );
    let mut setup = f.setup.clone();
    setup.newest = f.client().entries.lock().unwrap().last().map(cursor);
    assert_eq!(
        f.module.setup(f.route.clone(), setup),
        Ok(SetupAnswer::Ready)
    );
    f.module.idle_foreground(f.key()).await.unwrap();
    // The execute pass lands the drop queued before the panic.
    f.notice(1, None, Some(70_000)).await;
    let offered = f.client().offered.lock().unwrap().clone();
    assert_eq!(offered.len(), 1);
    let view = serde_json::to_string(&offered[0]).unwrap();
    assert!(view.contains("[dropped §2§]"), "{view}");
}

/// A slot whose worker is gone is made anew, also before the panic that ended
/// the worker was noticed.
#[tokio::test(start_paused = true)]
async fn a_slot_whose_worker_is_gone_is_made_anew() {
    let f = Fixture::new("worker", true).await;
    lose_worker(&f);
    assert_eq!(
        f.module.setup(f.route.clone(), f.setup.clone()),
        Ok(SetupAnswer::Ready)
    );
    f.module.idle_foreground(f.key()).await.unwrap();
    lose_worker(&f);
    f.module
        .pre_user(f.key(), "A person's words.", 1_800_000_000_000)
        .await;
    f.module.idle_foreground(f.key()).await.unwrap();
}

/// A job can start a new worker before the panic that ended the last one is
/// noticed. That worker never read the chat, so its notices wait for a Setup.
#[tokio::test(start_paused = true)]
async fn a_worker_started_before_the_panic_was_noticed_waits_for_a_setup() {
    let f = Fixture::new("worker", true).await;
    let (ended, _) = mpsc::unbounded_channel();
    let ended = ended.downgrade();
    Module::worker_panicked(&f.module.inner, f.key(), &ended, "notice");
    assert_eq!(
        f.module.notice(f.key(), unread_notice(&f, 1)),
        Ok(NoticeAnswer::SetupRequired)
    );
}

/// A chat with enough unsummarized messages that a notice near the threshold
/// starts a summary run, which ends at its first question to routing.
async fn chat_due_a_summary() -> Fixture {
    let f = Fixture::new("head", false).await;
    let long = |ordinal: u64| {
        let words = PartBody::Text {
            text: "history ".repeat(4_000).into(),
        };
        let role = if ordinal.is_multiple_of(2) {
            Role::Assistant
        } else {
            Role::User
        };
        let parts = vec![Part::new("p", words).with_tag(ordinal)];
        Entry::new(ordinal, format!("m{ordinal}"), role, ordinal, parts)
    };
    let mut entries = f.client().entries.lock().unwrap().clone();
    entries.extend((5..=28).map(long));
    *f.client().entries.lock().unwrap() = entries;
    *f.client().panics_in.lock().unwrap() = "select";
    f
}

/// The run goes on without the worker that started it, and nothing else would
/// say that its result was lost.
#[tokio::test(start_paused = true)]
async fn a_summary_run_whose_worker_is_gone_is_named_in_the_log() {
    let f = chat_due_a_summary().await;
    // The run is still reading the transcript when its worker goes.
    *f.client().read_delay.lock().unwrap() = Duration::from_secs(1);
    let log = crate::test_log::capture();
    let running = || *f.module.inner.summaries_running.lock().unwrap();
    f.enqueue_notice(1, None, Some(75_000));
    tokio::time::timeout(Duration::from_secs(60), async {
        while running() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        lose_worker(&f);
        while running() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run starts and ends");
    let log = log.text();
    let dropped: Vec<_> = log
        .lines()
        .filter(|line| line.contains("a summary run's result is dropped"))
        .collect();
    assert_eq!(dropped.len(), 1, "{log}");
    assert!(
        dropped[0].contains("WARN") && dropped[0].contains("from_ordinal="),
        "{log}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_summary_run_that_panicked_has_ended() {
    let f = chat_due_a_summary().await;
    let log = crate::test_log::capture();
    f.enqueue_notice(1, None, Some(75_000));
    tokio::time::timeout(Duration::from_secs(60), f.module.idle_foreground(f.key()))
        .await
        .expect("the run that panicked still counts as running")
        .unwrap();
    assert!(log.text().contains("job=summary"), "{}", log.text());
    assert_eq!(*f.module.inner.summaries_running.lock().unwrap(), 0);
    *f.client().panics_in.lock().unwrap() = "";
    // A chat that waits for a summary never goes quiet.
    f.wait_for_quiet().await;
    assert!(f.quiet(), "the chat still waits for its summary");
}
