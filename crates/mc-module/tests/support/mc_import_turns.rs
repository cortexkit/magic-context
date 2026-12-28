//! An unrelated session sends scripted turns while import writes the shared store.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use cortexkit_role_compaction::{
    notice::{Conditions, NoticeRequest},
    part::{Part, PartBody},
    read::{Cursor, Entry, Head, ReadPage, ReadRequest, Role, Select, SessionRef},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{SelectAnswer, SelectRequest},
};
use mc_module::{
    client::{Child, ClientError, RunnerClient},
    context_db::ContextDb,
    module::Module,
    pass::Settings,
    route::Route,
    routing::{RouteError, Router},
    store::Store,
};

use super::{Fixture, CHAT};

#[derive(Clone, Default)]
struct Runner(Arc<Mutex<Vec<Entry>>>);

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, &entry.mid, entry.digest.clone())
}

impl Runner {
    fn turn(&self) -> Cursor {
        let mut entries = self.0.lock().unwrap();
        for (role, text) in [
            (Role::User, "Check the parser please."),
            (Role::Assistant, "The checks passed."),
        ] {
            let ordinal = entries.len() as u64 + 1;
            let mut part = Part::new("text", PartBody::Text { text: text.into() });
            part.tag = Some(ordinal);
            entries.push(Entry::new(
                ordinal,
                format!("active-{ordinal}"),
                role,
                ordinal,
                vec![part],
            ));
        }
        cursor(entries.last().unwrap())
    }
}

impl RunnerClient for Runner {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        let entries = self.0.lock().unwrap();
        let selected = match request.select {
            Select::After {
                after_ordinal,
                limit,
            } => entries
                .iter()
                .filter(|entry| entry.ordinal > after_ordinal.unwrap_or(0))
                .take(limit.unwrap_or(u64::MAX) as usize)
                .cloned()
                .collect(),
            Select::Mids { mids } => entries
                .iter()
                .filter(|entry| mids.contains(&entry.mid))
                .cloned()
                .collect(),
            other => panic!("unexpected concurrent read: {other:?}"),
        };
        let mut head = Head::new();
        head.newest = entries.last().map(cursor);
        Ok(ReadPage::new(selected, head))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        Ok(ApplyViewAnswer::Accepted)
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::new())
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("a short turn needs no reminders")
    }
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("the other chat does not summarize")
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        panic!("no child run started")
    }
}

impl Router for Runner {
    async fn select(&self, _: SelectRequest) -> Result<SelectAnswer, RouteError> {
        panic!("the other chat has no child")
    }
    async fn report(&self, _: ReportRequest) {
        panic!("no child run started")
    }
}

pub(super) async fn alongside<T>(
    fixture: &Fixture,
    importing: impl Future<Output = T>,
) -> (T, usize) {
    let engine = &fixture.backend.engine;
    let runner = Runner::default();
    let module = Module::with_journal(
        runner.clone(),
        Settings::default(),
        Some(ContextDb::open(&fixture.dir.path().join("mc.db")).unwrap()),
        Some(Store::open(&engine.session_store).unwrap()),
        engine.journal.clone(),
        false,
    );
    let key = SessionRef::new("scripted", "opencode2", "active-unrelated-chat");
    let route = Route {
        session: key.clone(),
        project: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
        workdir: None,
    };
    let model = ModelRef::new("test", "fixture");
    let rules = ProviderRules::new(SignedParts::None, EditCost::Suffix);
    module
        .setup(
            route,
            SetupRequest::new(
                "worker",
                model.clone(),
                200_000,
                10_000,
                rules.clone(),
                vec![],
                1,
            ),
        )
        .unwrap();
    module.idle_foreground(&key).await.unwrap();
    let gate = engine.journal.gate().clone();
    let (done, mut until) = tokio::sync::oneshot::channel();
    let turn = |seq| {
        let module = &module;
        let key = &key;
        let notice = NoticeRequest::new(
            seq,
            Conditions::new(model.clone(), 200_000, 10_000, rules.clone()),
        )
        .with_newest(runner.turn());
        async move {
            module.notice(key, notice).unwrap();
            module.idle_foreground(key).await.unwrap();
            module.search_idle(key).await
        }
    };
    let active = async {
        let mut turns = 0;
        let mut overlapping_turns = 0;
        let mut busy_index_attempts = 0;
        loop {
            tokio::select! {
                _ = &mut until => break,
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            let already_held = gate.check_any_runner("opencode2", CHAT).is_err();
            turns += 1;
            if let Err(error) = turn(turns).await {
                assert!(
                    error.contains("database is locked"),
                    "unexpected search error: {error}"
                );
                busy_index_attempts += 1;
            }
            if already_held && gate.check_any_runner("opencode2", CHAT).is_err() {
                overlapping_turns += 1;
            }
        }
        // A busy background index resumes on the next notice. Verify it
        // catches up after the import rather than treating busy as data loss.
        turns += 1;
        turn(turns).await.unwrap();
        let watermark: i64 = fixture
            .db()
            .query_row(
                "SELECT last_indexed_ordinal FROM message_history_index WHERE session_id=?1",
                [&key.session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            watermark,
            i64::try_from(2 * turns).unwrap(),
            "the other chat must index both messages of each turn"
        );
        assert!(
            overlapping_turns >= 2,
            "the other chat must keep completing turns under the import hold"
        );
        println!("other_chat_completed_turns={turns} other_chat_index_busy={busy_index_attempts}");
        overlapping_turns
    };
    tokio::join!(
        async {
            let result = importing.await;
            done.send(()).unwrap();
            result
        },
        active
    )
}
