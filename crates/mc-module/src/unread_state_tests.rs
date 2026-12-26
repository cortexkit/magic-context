//! A module that restarts over stores it can't read: the chat waits, and
//! what an earlier process decided for it is still there once a read works.

use super::*;
use crate::session::wrapup_switch::SwitchWrapupAnswer;
use crate::store::Durable;

/// A chat an earlier process served, and a module started over its stores.
struct Restarted {
    module: Module<Client>,
    before: Fixture,
}

impl Restarted {
    /// `change` edits the state the earlier process left.
    async fn new(change: impl FnOnce(&mut Durable)) -> Self {
        let before = Fixture::new("worker", true).await;
        let store = before.module.inner.store.as_ref().unwrap();
        let mut state = store.load(before.key()).unwrap();
        state.queued.insert(("b".into(), "p".into()));
        change(&mut state);
        store.save(before.key(), &state).unwrap();
        let dir = before._dir.path();
        let client = Client::default();
        *client.entries.lock().unwrap() = before.client().entries.lock().unwrap().clone();
        let module = Module::new(
            client,
            Settings::default(),
            Some(ContextDb::open(&dir.join("context.db")).unwrap()),
            Some(Store::open(&dir.join("sessions.db")).unwrap()),
        );
        Self { module, before }
    }

    fn key(&self) -> &SessionRef {
        self.before.key()
    }

    fn sql(&self, file: &str, sql: &str) {
        rusqlite::Connection::open(self.before._dir.path().join(file))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    fn hide_state(&self) {
        self.sql(
            "sessions.db",
            "ALTER TABLE sessions RENAME TO sessions_hidden",
        );
    }

    fn show_state(&self) {
        self.sql(
            "sessions.db",
            "ALTER TABLE sessions_hidden RENAME TO sessions",
        );
    }

    fn hide_summaries(&self) {
        self.sql(
            "context.db",
            "ALTER TABLE compartments RENAME TO compartments_hidden",
        );
    }

    fn show_summaries(&self) {
        self.sql(
            "context.db",
            "ALTER TABLE compartments_hidden RENAME TO compartments",
        );
    }

    /// Summary 0 covers messages `a` and `b`.
    fn add_summary(&self) {
        self.sql(
            "context.db",
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                start_message_id, end_message_id, title, content, p1, created_at)
             VALUES ('s1', 'mock', 0, 1, 2, 'a', 'b', 'Work', 'Work', 'Work', 1)",
        );
    }

    async fn setup(&self) {
        self.module
            .setup(self.before.route.clone(), self.before.setup.clone())
            .unwrap();
        self.module.idle_foreground(self.key()).await.unwrap();
    }

    async fn notice(&self, seq: u64, tokens: u64) {
        let mut conditions = self.before.conditions.clone();
        conditions.statement_seq = Some(seq + 1);
        conditions.last_prompt_tokens = Some(tokens);
        let mut notice = NoticeRequest::new(seq, conditions);
        notice.newest = self
            .before
            .client()
            .entries
            .lock()
            .unwrap()
            .last()
            .map(cursor);
        assert_eq!(
            self.module.notice(self.key(), notice),
            Ok(NoticeAnswer::Received)
        );
        self.module.idle_foreground(self.key()).await.unwrap();
    }

    /// Let the pause before the next read pass, with no job asking for it.
    async fn pause(&self) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        self.module.idle_foreground(self.key()).await.unwrap();
    }

    /// The error code with which "Summarize history" is refused.
    async fn wrapup(&self, method: &str) -> String {
        use cortexkit_role_user_commands as wire;
        let key = self.key();
        let preview = wire::ModulePreviewRequest::new(
            "wrapup",
            wire::Subject::session(wire::SessionRef::new(
                &key.runner,
                &key.harness,
                &key.session,
            )),
            Default::default(),
            wire::Caller::new("desktop", "operator_app"),
        );
        let params = if method == "commands.run" {
            json!(wire::ModuleRunRequest::new(preview, "version", "request"))
        } else {
            json!(preview)
        };
        let caller = subc_protocol::Principal::Reserved {
            module_id: "occipital".into(),
        };
        let body = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
        self.module
            .command_request(&caller, &body)
            .await
            .unwrap_err()
            .code
    }

    fn saved(&self) -> Durable {
        self.module
            .inner
            .store
            .as_ref()
            .unwrap()
            .load(self.key())
            .expect("the chat has a saved state")
    }

    fn offered(&self) -> usize {
        self.module.inner.client.offered.lock().unwrap().len()
    }
}

fn queued() -> std::collections::BTreeSet<(String, String)> {
    [("b".into(), "p".into())].into()
}

#[tokio::test(start_paused = true)]
async fn a_setup_waits_for_a_state_that_cannot_be_read() {
    let r = Restarted::new(|_| {}).await;
    r.hide_state();
    r.setup().await;
    r.show_state();
    // Any save the Setup left to be tried again would land here.
    r.module.idle_foreground(r.key()).await.unwrap();
    assert_eq!(r.saved().queued, queued());

    // Nothing else arrives for the chat: the worker reads again by itself.
    r.pause().await;
    assert_eq!(
        r.saved().queued,
        queued(),
        "the Setup ran from the saved state"
    );
    let reply = r
        .module
        .tool(&r.before.route, "ctx_reduce", json!({"drop":"3"}))
        .await
        .unwrap();
    assert!(reply.contains("1 tag stamped"), "{reply}");
    r.module.idle_foreground(r.key()).await.unwrap();
    assert_eq!(r.saved().queued.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn jobs_behind_a_waiting_setup_run_after_it_in_order() {
    let r = Restarted::new(|_| {}).await;
    r.hide_state();
    r.setup().await;
    // At the execute threshold this notice hands the queued drop over, but
    // only to a session the Setup made.
    r.notice(1, 90_000).await;
    r.notice(2, 90_000).await;
    assert_eq!(r.offered(), 0);
    let ride = r
        .module
        .ride(
            r.key(),
            RideRequest::new(
                vec![cortexkit_role_compaction::ride::RideCause::CacheExpired],
                1_000,
                r.before.conditions.clone(),
            ),
        )
        .await;
    assert!(matches!(ride, Ok(RideAnswer::Nothing)), "{ride:?}");
    r.show_state();
    r.pause().await;
    assert!(r.offered() > 0, "the notices ran on the restored session");
    assert!(r.saved().queued.is_empty(), "the view carries the drop");
}

#[tokio::test(start_paused = true)]
async fn summaries_that_cannot_be_read_do_not_take_the_saved_cut_away() {
    let r = Restarted::new(|state| state.cut = Some(2)).await;
    r.add_summary();
    r.hide_summaries();
    r.setup().await;
    r.notice(1, 10_000).await;
    r.show_summaries();
    r.module.idle_foreground(r.key()).await.unwrap();
    assert_eq!(r.saved().cut, Some(2), "while the Setup waits");
    r.pause().await;
    let saved = r.saved();
    assert_eq!(saved.cut, Some(2), "after the Setup");
    assert_eq!(saved.queued, queued());
}

#[tokio::test(start_paused = true)]
async fn each_first_job_of_an_unreadable_chat_is_refused_and_changes_nothing() {
    let r = Restarted::new(|_| {}).await;
    for unreadable in ["state", "summaries"] {
        match unreadable {
            "state" => r.hide_state(),
            _ => r.hide_summaries(),
        }
        let tool = r
            .module
            .tool(&r.before.route, "ctx_reduce", json!({"drop":"3"}))
            .await;
        assert!(
            matches!(&tool, Err(ModuleError::Tool(why)) if why.contains("can't read")),
            "{unreadable}: {tool:?}"
        );
        assert!(matches!(
            r.module.switch_wrapup(r.key()).await.unwrap(),
            SwitchWrapupAnswer::SummariesUnread
        ));
        let (reply, answer) = oneshot::channel();
        r.module
            .send(
                r.key(),
                Job::Recent {
                    budget: 1_000,
                    reply,
                },
            )
            .unwrap();
        assert_eq!(answer.await.unwrap().unwrap_err().code, "transient");
        assert_eq!(r.wrapup("commands.run").await, "store_unavailable");
        assert_eq!(r.wrapup("commands.preview").await, "store_unavailable");
        r.module.idle_foreground(r.key()).await.unwrap();
        match unreadable {
            "state" => r.show_state(),
            _ => r.show_summaries(),
        }
        assert_eq!(r.saved().queued, queued(), "{unreadable}");
    }
    r.module
        .tool(&r.before.route, "ctx_reduce", json!({"drop":"3"}))
        .await
        .unwrap();
}

/// Before the chat has a worker, these are answered or given one from a look
/// at the store. That look may fail as well.
#[tokio::test(start_paused = true)]
async fn an_unreadable_chat_without_a_worker_is_not_taken_for_an_unknown_one() {
    for method in ["commands.preview", "commands.run"] {
        let r = Restarted::new(|_| {}).await;
        r.hide_state();
        assert_eq!(r.wrapup(method).await, "store_unavailable", "{method}");
    }
    let r = Restarted::new(|_| {}).await;
    r.hide_state();
    assert!(matches!(
        r.module.switch_wrapup(r.key()).await.unwrap(),
        SwitchWrapupAnswer::SummariesUnread
    ));
}

#[tokio::test(start_paused = true)]
async fn questions_about_an_unreadable_chat_are_not_answered_as_an_unknown_one() {
    let r = Restarted::new(|_| {}).await;
    assert!(r.module.chat_tool_selection(r.key()).1);
    r.hide_state();
    assert_eq!(
        r.module.chat_tool_selection(r.key()),
        (crate::catalog::Preset::Head, true)
    );
    let never = SessionRef::new("runner", "mock", "never");
    r.show_state();
    assert!(!r.module.chat_tool_selection(&never).1);
}

#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_the_state_it_has_to_change() {
    let r = Restarted::new(|state| {
        state.wrapup_target = Some(crate::session::wrapup::Target {
            until: 4,
            last_mid: "c".into(),
            switch: false,
        });
    })
    .await;
    r.hide_state();
    let key = cortexkit_role_tool_provider::stop_session::SessionKey::new(
        &r.key().runner,
        &r.key().harness,
        &r.key().session,
    );
    // Answered although the store stays unreadable.
    r.module.stop_session(key, "stop".into()).await;
    r.show_state();
    assert!(r.saved().wrapup_retry.is_none());
    r.pause().await;
    let saved = r.saved();
    assert!(saved.wrapup_target.is_some());
    assert!(saved.wrapup_retry.unwrap().stopped());
}

/// Withdrawing saves the state it read. What is left of a damaged row must
/// not be saved over the row before the row was set aside.
#[tokio::test(start_paused = true)]
async fn queued_sends_of_a_damaged_chat_leave_its_row_alone() {
    let r = Restarted::new(|state| {
        state.reminder_records = serde_json::from_value(json!({
            "clock": {"send_id": "mc.clock_note:counter:7", "sent_at_ms": 1,
                "expires_at_ms": 2, "last_sent_before": null,
                "ride_only": {"submission_id": "queued"}},
        }))
        .unwrap();
    })
    .await;
    r.sql(
        "sessions.db",
        "UPDATE sessions SET state = json_set(state, '$.wrapup_target', 7)",
    );
    let client = r.module.inner.client.as_ref();
    // With this the runner is asked about the send, and it knows none.
    client.notes.lock().unwrap().modes = Some(vec![Mode::ToolResult]);
    let store = r.module.inner.store.as_ref().unwrap();
    retract_cold_sends(store, client, r.key()).await;
    assert!(store.read_state(r.key()).is_err(), "the row is as it was");
}

#[tokio::test(start_paused = true)]
async fn a_damaged_chat_starts_and_does_not_hold_up_another() {
    let r = Restarted::new(|_| {}).await;
    r.sql("sessions.db", "UPDATE sessions SET state = 'not JSON'");
    let mut other = r.before.route.clone();
    other.session = SessionRef::new("runner", "mock", "s2");
    r.setup().await;
    r.module
        .setup(other.clone(), r.before.setup.clone())
        .unwrap();
    r.module.idle_foreground(&other.session).await.unwrap();
    let store = r.module.inner.store.as_ref().unwrap();
    assert!(store.load(&other.session).is_some());
    assert!(r.saved().queued.is_empty(), "the chat started afresh");
    let kept: String = rusqlite::Connection::open(r.before._dir.path().join("sessions.db"))
        .unwrap()
        .query_row(
            "SELECT content FROM unreadable_states WHERE session = 's1' AND item = 'state'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, "not JSON");
}

/// A chat moved here with its summaries but not its state.
#[tokio::test(start_paused = true)]
async fn a_chat_without_a_row_starts_at_once_with_its_summaries() {
    let r = Restarted::new(|_| {}).await;
    r.sql("sessions.db", "DELETE FROM sessions");
    r.add_summary();
    r.setup().await;
    let saved = r.saved();
    assert!(saved.queued.is_empty());
    assert!(saved.marker_possible, "its first Setup may offer a view");
}
