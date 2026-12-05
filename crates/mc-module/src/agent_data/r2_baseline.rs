use super::restore::{restore_file, restore_params, ARCHIVED, RESTORE, RESTORE_AGAIN};
use super::*;
use crate::agent_data::crash::{self, Mode, Plan};
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::task::Poll;

const OLD: &str = "pj-0000000000000001";
const NEW: &str = "pj-0000000000000002";
const NEWER_ARCHIVE: &str = "aacc12213344778899110aabbcccfdde";

async fn assert_waiting_for_cut(a: &Machine, mut repeat: Pin<&mut impl Future>) {
    let lock = a.module.inner.agent_data.observe_cut_mutex(RESTORE);
    let before = lock.strong_count();
    assert_eq!(before, 2, "only the map and the first request own the lock");
    assert!(poll_fn(|cx| Poll::Ready(repeat.as_mut().poll(cx).is_pending())).await);
    // A repeat waiting for the cut owns a clone of that cut's mutex. A
    // repeat that reached subsequent SQLite work could also poll pending.
    assert_eq!(
        lock.strong_count(),
        before + 1,
        "the repeat's pending lock future must own the same cut mutex"
    );
}

async fn archived(project: &str) -> Machine {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", project);
    a.conn()
        .execute("UPDATE memory_pending_facts SET project_path=?1", [project])
        .unwrap();
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    restore_file(&a.shared, ARCHIVED, RESTORE_AGAIN, "s1");
    a
}

#[tokio::test]
async fn project_neutral_baselines_keep_content_and_the_rest_of_the_stage_key() {
    let a = archived(OLD).await;
    let conn = a.conn();
    conn.execute(
        "UPDATE memory_stage_attempts SET stage_key=?1",
        [json!([NEW, "pub-s1", 1, "turn_one"]).to_string()],
    )
    .unwrap();
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    conn.execute(
        "UPDATE notes SET content='changed after archive' WHERE session_id='s1'",
        [],
    )
    .unwrap();
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["advanced"]);
    conn.execute(
        "UPDATE notes SET content='a note' WHERE session_id='s1'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE memory_stage_attempts SET stage_key=?1",
        [json!([NEW, "pub-s1", 2, "turn_one"]).to_string()],
    )
    .unwrap();
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["advanced"]);
}

#[tokio::test]
async fn an_unmarked_baseline_keeps_the_raw_project_id_comparison() {
    let a = archived(OLD).await;
    let raw = a.fingerprint("s1").digest;
    a.module
        .journal()
        .change(|contents| contents.session_mut(RUNNER, HARNESS, "s1").baseline = Some(raw))
        .unwrap();
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    crate::legacy_projects::joins::apply_project_join_for_test(
        a.module.inner.db.as_ref().unwrap(),
        OLD,
        NEW,
    );
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["advanced"]);
}

#[tokio::test]
async fn rekey_collision_that_discards_a_published_stage_is_a_content_change() {
    let (a, _) = machines(&["s1"]);
    seed(&a.conn(), "s1", OLD);
    a.conn().execute("INSERT INTO memory_stage_attempts
        (stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,carrier,state,request_json,started_at)
        VALUES (?1,?2,'pub-s1',1,'turn_one','s1',?3,'ck-mc','superseded','{}',1)",
        params![json!([NEW, "pub-s1", 1, "turn_one"]).to_string(), NEW, HARNESS]).unwrap();
    a.archive(ARCHIVED, &["s1"]).await;
    restore_file(&a.shared, ARCHIVED, RESTORE, "s1");
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["at_cut"]);
    crate::legacy_projects::joins::apply_project_join_for_test(
        a.module.inner.db.as_ref().unwrap(),
        OLD,
        NEW,
    );
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM memory_stage_attempts WHERE state='published'"
        ),
        0
    );
    assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["advanced"]);
    let refusal = a
        .restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap_err();
    assert_eq!(code(&refusal), "local_advanced");
    assert!(
        refusal
            .message
            .contains("4 rows in its selection, 2 other rows under keys the install would write"),
        "{refusal:?}"
    );
    assert_eq!(a.gate("s1"), Err(SESSION_MOVED));
}

#[tokio::test]
async fn diverged_does_not_read_an_activating_chat_and_a_repeat_waits_for_its_receipt() {
    let a = archived(OLD).await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let plan = Plan::at("activate installing", 0, Mode::Pause);
    let (first, repeat) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        ),
        async {
            plan.reached().await;
            assert_eq!(a.status(RESTORE).await, "imported");
            a.shared.door.lock().unwrap().cut_read_refusal = Some("cut_not_ready");
            assert_eq!(a.diverged(RESTORE, &["s1"]).await.unwrap(), ["unknown"]);
            a.shared.door.lock().unwrap().cut_read_refusal = None;
            let repeat = a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"]);
            tokio::pin!(repeat);
            assert_waiting_for_cut(&a, repeat.as_mut()).await;
            plan.go_on();
            repeat.await
        }
    );
    assert_eq!(first.unwrap(), json!({}));
    assert_eq!(repeat.unwrap(), json!({}));
    assert_eq!(a.status(RESTORE).await, "activated");
    assert_eq!(
        a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap(),
        json!({})
    );
}

#[tokio::test]
async fn an_import_resend_waits_while_the_cut_is_unrecorded_then_gets_the_same_bytes() {
    let a = archived(OLD).await;
    let wire = serde_json::to_vec(&json!({"method":"agent_data.import",
        "params": restore_params(RESTORE, Some(ARCHIVED), &["s1"])}))
    .unwrap();
    let plan = Plan::at("import staged", 0, Mode::Pause);
    let (first, again) = tokio::join!(
        crash::PLAN.scope(Arc::clone(&plan), a.module.agent_data(ENTORHINAL, &wire)),
        async {
            plan.reached().await;
            assert_eq!(a.status(RESTORE).await, "none");
            let repeat = a.module.agent_data(ENTORHINAL, &wire);
            tokio::pin!(repeat);
            assert_waiting_for_cut(&a, repeat.as_mut()).await;
            plan.go_on();
            repeat.await.unwrap()
        }
    );
    assert_eq!(first.unwrap(), again);
    assert_eq!(a.status(RESTORE).await, "imported");
    assert_eq!(a.module.agent_data(ENTORHINAL, &wire).await.unwrap(), again);
}

#[tokio::test]
async fn diverged_is_unknown_for_an_activating_broca_ref_not_bound_yet() {
    let shared = Arc::new(Shared::default());
    bind_broca(&shared, "s1");
    let (a, b) = (Machine::new(&shared), Machine::new(&shared));
    seed(&a.conn(), "s1", PROJECT);
    let reference = broca_ref("s1");
    a.broca_out(CUT, &[&reference]).await;
    unbind(&shared, &reference);
    b.broca("import", CUT, &[&reference]).await.unwrap();
    a.broca("release", CUT, &[&reference]).await.unwrap();
    let refs = [&reference];
    let plan = Plan::at("activate installing", 0, Mode::Pause);
    let (activated, ()) = tokio::join!(
        crash::PLAN.scope(Arc::clone(&plan), b.broca("activate", CUT, &refs)),
        async {
            plan.reached().await;
            assert_eq!(b.broca_diverged(CUT, &[&reference]).await, ["unknown"]);
            plan.go_on();
        }
    );
    activated.unwrap();
}

#[tokio::test]
async fn a_door_read_can_finish_while_another_cut_is_activating() {
    let a = archived(OLD).await;
    let import = Plan::at("import snapshot read", 0, Mode::Pause);
    let diverged = Plan::at("diverged snapshot read", 0, Mode::Pause);
    let (lost, compared, ()) = tokio::join!(
        crash::PLAN.scope(
            Arc::clone(&import),
            a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        ),
        crash::PLAN.scope(Arc::clone(&diverged), a.diverged(RESTORE_AGAIN, &["s1"])),
        async {
            import.reached().await;
            diverged.reached().await;
            a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
                .await
                .unwrap();
            let lock = hold_store(&a);
            a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
                .await
                .unwrap_err();
            drop(lock);
            assert_eq!(
                a.moving("s1"),
                Some((RESTORE.to_owned(), MovingState::Activating))
            );
            import.go_on();
            diverged.go_on();
        }
    );
    assert_eq!(code(&lost.unwrap_err()), "invalid_state");
    assert!(!import.passed().iter().any(|point| point == "import staged"));
    assert_eq!(compared.unwrap(), ["unknown"]);
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
}

#[tokio::test]
async fn a_finished_install_logs_a_mismatch_and_keeps_its_expected_baseline() {
    let a = archived(OLD).await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let plan = Plan::at("activate installing", 0, Mode::Pause);
    let ((activated, log), expected) = tokio::join!(
        crate::test_log::logged_async(crash::PLAN.scope(
            Arc::clone(&plan),
            a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        )),
        async {
            plan.reached().await;
            let saved = a.entry("s1").unwrap().baseline.unwrap();
            a.conn().execute("INSERT INTO notes(type,status,content,session_id,project_path,created_at,updated_at,harness)
                VALUES ('session','active','unexpected added note','s1',?1,5,5,?2)", params![OLD,HARNESS]).unwrap();
            plan.go_on();
            saved
        }
    );
    activated.unwrap();
    let actual = a.marked_fingerprint("s1");
    assert_ne!(expected, actual);
    assert_eq!(a.entry("s1").unwrap().baseline, Some(expected.clone()));
    assert_eq!(
        log.matches("the installed session differs from its trial")
            .count(),
        1,
        "{log}"
    );
    assert!(
        log.contains(&expected) && log.contains(&actual) && log.contains(RESTORE),
        "{log}"
    );
    assert_eq!(
        a.diverged(RESTORE_AGAIN, &["s1"]).await.unwrap(),
        ["advanced"]
    );
    assert_eq!(a.gate("s1"), Ok(()));
}

#[tokio::test]
async fn the_expected_baseline_describes_rows_the_trial_actually_wrote() {
    let a = archived(OLD).await;
    let incoming = a.marked_fingerprint("s1");
    a.conn()
        .execute_batch(
            "CREATE TRIGGER trial_changes_note AFTER INSERT ON notes BEGIN
        UPDATE notes SET content='content from the trigger' WHERE id=NEW.id;
        END;",
        )
        .unwrap();
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    let actual = a.marked_fingerprint("s1");
    assert_ne!(actual, incoming);
    assert_eq!(a.entry("s1").unwrap().baseline, Some(actual));
}

#[tokio::test]
async fn stated_limit_other_lineage_clears_session_id_only_state_across_harnesses() {
    let a = archived(OLD).await;
    a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.conn().execute_batch("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
          VALUES ('s1','opencode',80,201,204,'other harness','other harness',1);
        INSERT INTO lkg_slot_chunks(session_id,chunk,hash,body) VALUES ('s1',1,'other','shared by session id');
        INSERT INTO compression_depth(session_id,harness,message_ordinal,depth) VALUES ('s1','opencode',201,1);").unwrap();
    a.archive(NEWER_ARCHIVE, &["s1"]).await;
    a.restore("import", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    a.restore("activate", RESTORE_AGAIN, Some(ARCHIVED), &["s1"])
        .await
        .unwrap();
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM lkg_slot_chunks WHERE session_id='s1'"
        ),
        0
    );
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM compartments WHERE session_id='s1' AND harness='opencode'"
        ),
        1
    );
    assert_eq!(
        count(
            &a.conn(),
            "SELECT count(*) FROM compression_depth WHERE session_id='s1' AND harness='opencode'"
        ),
        1
    );
}

// The test waits for silence after import and plain activation because nothing
// signals the decision not to wake the worker that migrates legacy project rows.
#[tokio::test]
async fn only_a_durable_install_of_a_legacy_key_wakes_its_mover() {
    use std::time::Duration;
    for (project, wake) in [(PROJECT, true), (OLD, false)] {
        let a = archived(project).await;
        a.restore("import", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        assert!(
            !a.module
                .legacy_wake()
                .install_woke(Duration::from_millis(5))
                .await
        );
        a.restore("activate", RESTORE, Some(ARCHIVED), &["s1"])
            .await
            .unwrap();
        assert_eq!(
            a.module
                .legacy_wake()
                .install_woke(Duration::from_millis(10))
                .await,
            wake,
            "{project}"
        );
    }
}
