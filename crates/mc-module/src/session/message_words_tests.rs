use super::*;
use crate::client::{Child, ClientError};
use crate::embedding::{circuit_tests::without_auto_advance, Provider};
use crate::search::rerank::Reranker;
use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::SendReply;
use serde_json::json;
use std::cell::RefCell;
use std::future::Future;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

type Hook = Box<dyn FnOnce(bool) + Send>;
thread_local! {
    static WORDS_HOOK: RefCell<Option<Hook>> = RefCell::default();
}

pub(super) fn take_hook() -> Option<Hook> {
    WORDS_HOOK.take()
}

fn on_words(hook: impl FnOnce(bool) + Send + 'static) {
    assert!(WORDS_HOOK.replace(Some(Box::new(hook))).is_none());
}

#[derive(Default)]
struct Runner {
    pins: std::sync::atomic::AtomicUsize,
}

impl RunnerClient for Runner {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        unreachable!()
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!()
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!()
    }
    async fn synapse_call(
        &self,
        _: &SessionRef,
        _: &str,
        method: &str,
        _: Value,
    ) -> Result<Value, String> {
        assert_ne!(method, "rerank.score", "an unavailable model cannot score");
        if method == "models.list" {
            self.pins.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Err("unknown_module".into())
    }
}

fn fixture() -> (tempfile::TempDir, Arc<ContextDb>, Session) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
         VALUES('asking',1,'m1','user','How does the hawthorn parser handle its branches?');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
         VALUES('asking',1,last_insert_rowid(),1);",
        )
        .unwrap()
    });
    let session = Session::tools_only(
        &crate::route::Route {
            session: SessionRef::new("test", "mock", "asking"),
            project: Some(crate::route::Project {
                id: "garden".into(),
                root: dir.path().to_str().unwrap().into(),
            }),
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        },
        Some(db.clone()),
    );
    (dir, db, session)
}

fn settings(embedding: Option<Provider>, rerank: Reranker) -> Settings {
    Settings {
        embedding,
        rerank,
        ..Settings::default()
    }
}

async fn search(session: &mut Session, client: &Runner, settings: &Settings) -> String {
    let started = Instant::now() - Duration::from_secs(2);
    let mut timing = crate::tool_timing::ToolTiming::new(started);
    let input = json!({"query":"how does the hawthorn parser handle its branches", "sources":["message", "note"]});
    let answer = session
        .tool_timed(
            client,
            settings,
            "ctx_search",
            &input,
            ToolOptions {
                fork: true,
                dreamer: None,
            },
            &mut timing,
        )
        .await
        .unwrap();
    timing.log("ctx_search", &session.key, &input, &Default::default());
    assert!(
        answer.contains("hawthorn parser handle its branches?"),
        "{answer}"
    );
    answer
}

/// A real HTTP request whose reply can be held by the word read's channel.
async fn embed_after(ready: oneshot::Receiver<()>) -> (Provider, impl Future<Output = ()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/message-words", listener.local_addr().unwrap());
    let respond = async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert_ne!(socket.read(&mut [0; 8192]).await.unwrap(), 0);
        ready.await.expect("words never released the embedding");
        let body = r#"{"data":[{"embedding":[1,0]}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    };
    (Provider::for_test(&url, "test-model"), respond)
}

#[tokio::test(start_paused = true)]
async fn search_finishes_its_word_reads_before_the_embedding_answers() {
    without_auto_advance("words before the embedding", async {
        let (_dir, _, mut session) = fixture();
        let runner = Runner::default();
        let (read, ready) = oneshot::channel();
        on_words(|reranked| {
            assert!(!reranked);
            read.send(()).unwrap();
        });
        let (provider, respond) = embed_after(ready).await;
        let settings = settings(Some(provider), Reranker::Off);
        let capture = crate::test_log::capture();
        tokio::join!(search(&mut session, &runner, &settings), respond);
        let logs = capture.text();
        assert!(
            logs.contains("(ahead") && logs.contains("words_wait="),
            "{logs}"
        );
        assert!(logs.contains("embed=") && logs.contains("(ok)"), "{logs}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_panicked_ahead_read_falls_back_to_the_full_answer() {
    without_auto_advance("search after the ahead reader panics", async {
        let (_dir, _, mut session) = fixture();
        let runner = Runner::default();
        let expected = search(&mut session, &runner, &settings(None, Reranker::Off)).await;
        let (read, ready) = oneshot::channel();
        on_words(|_| {
            read.send(()).unwrap();
            panic!("word read panicked before publishing its result");
        });
        let (provider, respond) = embed_after(ready).await;
        let settings = settings(Some(provider), Reranker::Off);
        let (answer, ()) = tokio::join!(search(&mut session, &runner, &settings), respond);
        assert_eq!(answer, expected);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn failed_pin_uses_the_unreranked_word_depth_before_embedding_answers() {
    without_auto_advance("search while its model cannot be pinned", async {
        let (_dir, _, mut session) = fixture();
        let runner = Runner::default();
        let reranker = || Reranker::Synapse("synapse-missing-word-depth-test".into());
        let (read, ready) = oneshot::channel();
        on_words(|reranked| {
            assert!(
                !reranked,
                "a failed pin does not have a model for deep candidates"
            );
            read.send(()).unwrap();
        });
        let (provider, respond) = embed_after(ready).await;
        let with_embedding = settings(Some(provider), reranker());
        let capture = crate::test_log::capture();
        let (answer, ()) = tokio::join!(search(&mut session, &runner, &with_embedding), respond);
        let logs = capture.text();
        assert!(
            logs.contains("(ahead,skipped)") && logs.contains("words_wait="),
            "{logs}"
        );
        assert_eq!(runner.pins.load(std::sync::atomic::Ordering::Relaxed), 1);
        let expected = search(&mut session, &runner, &settings(None, reranker())).await;
        assert_eq!(answer, expected);
    })
    .await;
}

struct RefuseAfterWords(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl crate::spend::BudgetRoute for RefuseAfterWords {
    async fn call(
        &self,
        body: Vec<u8>,
        _: Duration,
    ) -> Result<Vec<u8>, crate::spend::RouteFailure> {
        use crate::ports_joined_tests::spend::verdicts::REFUSE;
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["method"], "budget.verdict");
        assert_eq!(request["params"]["kind"], "embedding");
        self.0.notified().await;
        Ok(REFUSE.as_bytes().to_vec())
    }

    async fn tracker(&self) -> Option<cortexkit_role_budget::CatalogAnswer> {
        Some(cortexkit_role_budget::CatalogAnswer::LimitsKnown)
    }
}

#[tokio::test(start_paused = true)]
async fn embedding_budget_refusal_reads_words_again_at_the_unreranked_depth() {
    without_auto_advance("discarding deep words after a refused embedding", async {
        let (_dir, _, mut session) = fixture();
        let runner = Runner::default();
        let expected = search(&mut session, &runner, &settings(None, Reranker::Off)).await;
        let endpoint = crate::embedding::circuit_tests::Endpoint::hanging().await;
        let reporter = crate::spend::Reporter::default();
        let words_ready = Arc::new(tokio::sync::Notify::new());
        reporter.bind_budget(RefuseAfterWords(words_ready.clone()));
        let (provider, rerank) =
            crate::ports_joined_tests::spend::configured(&endpoint, &reporter, true).await;
        on_words(move |reranked| {
            assert!(
                reranked,
                "the remote reranker initially asks for deep words"
            );
            words_ready.notify_one();
        });
        let capture = crate::test_log::capture();
        let answer = search(&mut session, &runner, &settings(Some(provider), rerank)).await;
        assert_eq!(
            answer,
            format!("{expected}\n{}", crate::spend::Limit::Project.notice())
        );
        let logs = capture.text();
        assert_eq!(logs.matches("summary_fts=").count(), 2, "{logs}");
        assert_eq!(
            endpoint
                .connections
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn with_only_the_reserved_live_place_words_are_read_in_the_old_order() {
    without_auto_advance("search with one remaining live place", async {
        let (_dir, db, mut session) = fixture();
        let reserved = db.try_spare_search_reader().unwrap();
        let (release, ready) = oneshot::channel();
        release.send(()).unwrap();
        let (provider, respond) = embed_after(ready).await;
        let settings = settings(Some(provider), Reranker::Off);
        let runner = Runner::default();
        let capture = crate::test_log::capture();
        tokio::join!(search(&mut session, &runner, &settings), respond);
        let logs = capture.text();
        assert!(
            !logs.contains("(ahead") && !logs.contains("words_wait="),
            "{logs}"
        );
        assert!(logs.find("embed=").unwrap() < logs.find("message_fts=").unwrap());
        assert!(logs.find("message_fts=").unwrap() < logs.find("note=").unwrap());
        drop(reserved);
    })
    .await;
}
