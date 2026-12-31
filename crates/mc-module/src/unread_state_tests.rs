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
        let path = self.before._dir.path().join(file);
        let conn = if file == "context.db" {
            crate::context_db::open_connection(&path, Default::default())
        } else {
            rusqlite::Connection::open(path)
        };
        conn.unwrap().execute_batch(sql).unwrap();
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
        assert_eq!(self.send_notice(seq, tokens), NoticeAnswer::Received);
        self.module.idle_foreground(self.key()).await.unwrap();
    }

    fn send_notice(&self, seq: u64, tokens: u64) -> NoticeAnswer {
        let notice = self.notice_request(seq, tokens);
        self.module.notice(self.key(), notice).unwrap()
    }

    fn notice_request(&self, seq: u64, tokens: u64) -> NoticeRequest {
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
        notice
    }

    /// How many jobs wait in memory for the stores.
    fn waiting(&self) -> usize {
        self.module.inner.jobs_unread.load(Ordering::Relaxed)
    }

    /// What a tool call that needs the chat's state is refused with.
    async fn refusal(&self, tool: &str, input: Value) -> String {
        match self.module.tool(&self.before.route, tool, input).await {
            Err(ModuleError::Tool(why)) => why,
            answer => panic!("{tool} was not refused: {answer:?}"),
        }
    }

    /// Overwrite the start of `table`'s first page, as a failing disk would.
    /// What was there comes back with [`Self::repair`].
    fn damage(&self, file: &str, table: &str) -> (u64, Vec<u8>) {
        use std::io::{Read, Seek, SeekFrom};
        let path = self.before._dir.path().join(file);
        self.touch(file);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let one = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
        // The page has to be in the file itself, not in the log beside it.
        assert_eq!(one("PRAGMA wal_checkpoint(TRUNCATE)"), 0, "{file} is busy");
        let root = one(&format!(
            "SELECT rootpage FROM sqlite_schema WHERE name = '{table}'"
        ));
        let at = ((root - 1) * one("PRAGMA page_size")) as u64;
        let mut was = vec![0; 100];
        let mut read = std::fs::File::open(&path).unwrap();
        read.seek(SeekFrom::Start(at)).unwrap();
        read.read_exact(&mut was).unwrap();
        self.overwrite(file, at, &[0xff; 100]);
        (at, was)
    }

    fn repair(&self, file: &str, (at, was): (u64, Vec<u8>)) {
        self.overwrite(file, at, &was);
        self.touch(file);
    }

    fn overwrite(&self, file: &str, at: u64, bytes: &[u8]) {
        use std::io::{Seek, SeekFrom, Write};
        let path = self.before._dir.path().join(file);
        let mut write = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        write.seek(SeekFrom::Start(at)).unwrap();
        write.write_all(bytes).unwrap();
        write.sync_all().unwrap();
    }

    /// Commit something, so every open connection reads the file again rather
    /// than its own copy of the pages.
    fn touch(&self, file: &str) {
        self.sql(file, "CREATE TABLE touched (x); DROP TABLE touched;");
    }

    /// Let the pause before the next read pass, with no job asking for it.
    async fn pause(&self) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        self.module.idle_foreground(self.key()).await.unwrap();
    }

    /// The error code with which "Summarize history" is refused.
    async fn wrapup(&self, method: &str) -> String {
        self.wrapup_error(method).await.code
    }

    async fn wrapup_error(&self, method: &str) -> subc_protocol::ErrorBody {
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
            host: false,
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

const HOUR: Duration = Duration::from_secs(60 * 60);

/// The runner believes ck-mc holds what it sent, so what is dropped has to be
/// asked for again, and what the stores hold must be left as it is.
#[tokio::test(start_paused = true)]
async fn jobs_do_not_pile_up_behind_a_store_that_never_answers() {
    let r = Restarted::new(|_| {}).await;
    r.hide_state();
    r.setup().await;
    for seq in 1..=1_000 {
        r.notice(seq, 10_000).await;
    }
    assert_eq!(r.waiting(), 1_001, "the Setup and every notice");
    let why = r.refusal("ctx_reduce", json!({"drop":"3"})).await;
    assert!(why.contains("try again shortly"), "{why}");

    tokio::time::sleep(HOUR).await;
    assert_eq!(r.waiting(), 0);
    assert_eq!(r.send_notice(1_001, 10_000), NoticeAnswer::SetupRequired);
    // `ctx_search` too: this chat was set up, so it has a history to miss.
    for (tool, input) in [
        ("ctx_reduce", json!({"drop":"3"})),
        ("ctx_search", json!({"query":"parser"})),
    ] {
        let why = r.refusal(tool, input).await;
        assert!(why.contains("can't read this session's stored"), "{why}");
        assert!(!why.contains("shortly"), "{why}");
    }
    for method in ["commands.preview", "commands.run"] {
        let error = r.wrapup_error(method).await;
        assert_eq!(error.code, "store_unavailable", "{method}");
        assert!(!error.message.contains("shortly"), "{method}: {error:?}");
    }

    r.show_state();
    assert_eq!(r.saved().queued, queued(), "nothing was saved over it");
    r.setup().await;
    r.notice(1, 90_000).await;
    r.notice(2, 90_000).await;
    assert!(
        r.offered() > 0,
        "the next Setup starts from the saved state"
    );
    assert!(r.saved().queued.is_empty(), "the view carries the drop");
}

/// A row that has to be set aside before its chat can start, in a store
/// another process is writing to.
#[tokio::test(start_paused = true)]
async fn a_store_locked_for_five_minutes_loses_nothing() {
    let r = Restarted::new(|_| {}).await;
    r.sql(
        "sessions.db",
        "UPDATE sessions SET state = json_set(state, '$.wrapup_target', 7)",
    );
    let writer = rusqlite::Connection::open(r.before._dir.path().join("sessions.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    r.setup().await;
    for seq in 1..=1_000 {
        r.notice(seq, 10_000 + seq).await;
    }
    tokio::time::sleep(Duration::from_secs(5 * 60)).await;
    assert_eq!(r.waiting(), 1_001);
    let why = r.refusal("ctx_reduce", json!({"drop":"3"})).await;
    assert!(why.contains("try again shortly"), "{why}");

    writer.execute_batch("ROLLBACK").unwrap();
    tokio::time::sleep(Duration::from_secs(61)).await;
    r.module.idle_foreground(r.key()).await.unwrap();
    assert_eq!(r.waiting(), 0);
    let saved = r.saved();
    let (_, conditions) = saved.compaction.expect("the Setup ran");
    assert_eq!(
        conditions.last_prompt_tokens,
        Some(11_000),
        "the last notice ran too"
    );
    assert!(
        saved.queued == queued() || r.offered() > 0,
        "the drop is still queued, or went with a view"
    );
    assert_eq!(r.send_notice(1_001, 10_000), NoticeAnswer::Received);
}

#[tokio::test(start_paused = true)]
async fn a_damaged_file_is_not_waited_for() {
    for (file, table) in [("sessions.db", "sessions"), ("context.db", "compartments")] {
        let r = Restarted::new(|state| state.cut = Some(2)).await;
        r.add_summary();
        let was = r.damage(file, table);
        r.setup().await;
        assert_eq!(r.waiting(), 0, "{file}");
        assert_eq!(
            r.send_notice(1, 10_000),
            NoticeAnswer::SetupRequired,
            "{file}"
        );
        let why = r.refusal("ctx_reduce", json!({"drop":"3"})).await;
        assert!(why.contains("damaged"), "{file}: {why}");
        let error = r.wrapup_error("commands.run").await;
        assert!(error.message.contains("damaged"), "{file}: {error:?}");

        r.repair(file, was);
        r.setup().await;
        r.notice(1, 10_000).await;
        let saved = r.saved();
        assert_eq!(saved.queued, queued(), "{file}");
        assert_eq!(saved.cut, Some(2), "{file}");
    }
}

#[tokio::test(start_paused = true)]
async fn one_damaged_summary_does_not_stop_the_chat() {
    let r = Restarted::new(|state| state.cut = Some(2)).await;
    r.add_summary();
    r.sql(
        "context.db",
        "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
            start_message_id, end_message_id, title, content, p1, importance, created_at)
         VALUES ('s1', 'mock', 1, 3, 3, 'c', 'c', 'Work', 'Work', 'Work', 'high', 1)",
    );
    r.setup().await;
    for seq in 1..=1_000 {
        r.notice(seq, 10_000).await;
    }
    tokio::time::sleep(HOUR).await;
    assert_eq!(r.waiting(), 0);
    let reply = r
        .module
        .tool(&r.before.route, "ctx_reduce", json!({"drop":"3"}))
        .await
        .unwrap();
    assert!(reply.contains("1 tag stamped"), "{reply}");
    assert_eq!(r.saved().cut, Some(2), "the whole summary still counts");
}

/// A move of the chat waits while a summarizer run counts for it.
#[tokio::test(start_paused = true)]
async fn a_summary_result_does_not_count_for_an_unreadable_chat_for_ever() {
    let r = Restarted::new(|_| {}).await;
    r.hide_state();
    r.setup().await;
    let runs = &r.module.inner.runs;
    let counted = runs.start(r.key());
    r.module
        .send(
            r.key(),
            Job::SummaryFinished(Box::new(Ok(None)), counted, None),
        )
        .unwrap();
    r.module.idle_foreground(r.key()).await.unwrap();
    assert!(runs.running(r.key()), "the result waits with the Setup");
    tokio::time::sleep(HOUR).await;
    assert!(!runs.running(r.key()));
}

#[tokio::test(start_paused = true)]
async fn a_stop_is_kept_when_the_jobs_it_waits_with_are_dropped() {
    let r = Restarted::new(|state| {
        state.wrapup_target = Some(crate::session::wrapup::Target {
            until: 4,
            last_mid: "c".into(),
            switch: false,
            host: false,
        });
    })
    .await;
    r.hide_state();
    r.setup().await;
    for request in ["first", "second"] {
        let key = cortexkit_role_tool_provider::stop_session::SessionKey::new(
            &r.key().runner,
            &r.key().harness,
            &r.key().session,
        );
        r.module.stop_session(key, request.into()).await;
    }
    tokio::time::sleep(HOUR).await;
    assert_eq!(r.waiting(), 1, "one stop");
    r.show_state();
    tokio::time::sleep(Duration::from_secs(61)).await;
    let _ = r.module.idle_foreground(r.key()).await;
    assert!(r.saved().wrapup_retry.unwrap().stopped());
}

/// The store can't say that such a chat has no saved state, but these two
/// tools need none.
#[tokio::test(start_paused = true)]
async fn a_chat_that_only_calls_tools_searches_without_a_readable_state() {
    let r = Restarted::new(|_| {}).await;
    let route = |session: &str| Route {
        session: SessionRef::new("runner", "mock", session),
        ..r.before.route.clone()
    };
    let calls = [
        ("ctx_search", json!({"query":"parser"})),
        ("ctx_memory", json!({"action":"list"})),
    ];
    let mut expected = Vec::new();
    for (tool, input) in &calls {
        expected.push(r.module.tool(&route("readable"), tool, input.clone()).await);
    }
    r.hide_state();
    for ((tool, input), expected) in calls.iter().zip(&expected) {
        let answer = r
            .module
            .tool(&route("unreadable"), tool, input.clone())
            .await;
        assert_eq!(&answer, expected, "{tool}");
    }
    // It may be a chat with a history after all, so nothing is settled.
    let reduce = r
        .module
        .tool(&route("unreadable"), "ctx_reduce", json!({"drop":"3"}))
        .await;
    assert!(
        matches!(&reduce, Err(ModuleError::Tool(why)) if why.contains("try again shortly")),
        "{reduce:?}"
    );
}

/// Whatever reads `mc.db` by itself, such as the apps and search, shows a
/// reverted summary until its row is gone. The next summary may be far off.
#[tokio::test(start_paused = true)]
async fn the_next_job_deletes_a_reverted_summary_that_could_not_be_deleted() {
    let r = Restarted::new(|_| {}).await;
    r.add_summary();
    r.setup().await;
    let stored = || -> i64 {
        rusqlite::Connection::open(r.before._dir.path().join("context.db"))
            .unwrap()
            .query_row(
                "SELECT count(*) FROM compartments WHERE session_id = 's1'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    r.sql(
        "context.db",
        "CREATE TRIGGER refuse BEFORE DELETE ON compartments
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;",
    );
    // The message the summary ends on is another one now.
    *r.module.inner.client.entries.lock().unwrap() = vec![text(1, "a"), text(2, "x")];
    let mut revert = r.notice_request(1, 10_000);
    revert.newest = Some(cursor(&text(2, "x")));
    revert
        .events
        .push(cortexkit_role_compaction::notice::Event::TranscriptChanged { from_ordinal: 2 });
    r.module.notice(r.key(), revert).unwrap();
    r.module.idle_foreground(r.key()).await.unwrap();
    assert_eq!(stored(), 1, "the delete failed");
    assert!(r.saved().reverted_summaries.is_some());

    r.sql("context.db", "DROP TRIGGER refuse");
    r.notice(2, 10_000).await;
    assert_eq!(stored(), 0);
    assert!(r.saved().reverted_summaries.is_none());
}
