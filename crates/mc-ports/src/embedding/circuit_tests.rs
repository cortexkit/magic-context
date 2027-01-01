use super::*;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Reply = Option<(u16, &'static str, bool)>;

/// Let real loopback I/O progress on a paused runtime without automatically
/// spending a request's deadline while waiting for the OS. A blocking task
/// holds the clock; the test can still explicitly advance product timers.
pub async fn without_auto_advance<T>(what: &str, work: impl std::future::Future<Output = T>) -> T {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (expired, watchdog) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        // Only a guard against a hang: thousands of rows take minutes on a
        // busy Intel Mac.
        if held.recv_timeout(Duration::from_secs(300))
            == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        {
            let _ = expired.send(());
        }
    });
    let result = tokio::select! {
        result = work => result,
        _ = watchdog => panic!("{what} must complete its real work"),
    };
    drop(release);
    result
}

/// The same for work that also waits for short timers of its own: the clock
/// runs at most twenty times as fast as real time, so it can't jump to a
/// distant deadline while real threads still work.
pub async fn with_running_clock<T>(what: &str, work: impl std::future::Future<Output = T>) -> T {
    without_auto_advance(what, async {
        tokio::pin!(work);
        loop {
            let tick = tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(1)));
            tokio::select! {
                result = &mut work => return result,
                _ = tick => tokio::time::advance(Duration::from_millis(20)).await,
            }
        }
    })
    .await
}

/// A real endpoint that can stall before headers or after sending headers.
pub struct Endpoint {
    pub url: String,
    pub connections: Arc<AtomicUsize>,
    reply: Arc<Mutex<Reply>>,
    accepted: tokio::sync::mpsc::UnboundedReceiver<()>,
    task: tokio::task::JoinHandle<()>,
}

fn endpoint_url(addr: SocketAddr) -> String {
    // The circuit breaker keeps state by URL after the listener closes, and
    // the kernel can give a new listener the same port.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("http://{addr}/v1/fixture-{id}")
}

impl Endpoint {
    pub async fn hanging() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::serve(listener)
    }

    fn serve(listener: tokio::net::TcpListener) -> Self {
        let url = endpoint_url(listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let reply: Arc<Mutex<Reply>> = Arc::default();
        let responses = reply.clone();
        let counter = connections.clone();
        let (tx, accepted) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut sockets = tokio::task::JoinSet::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let reply = *responses.lock().unwrap();
                let tx = tx.clone();
                sockets.spawn(async move {
                    let mut buffer = [0; 8192];
                    if !matches!(socket.read(&mut buffer).await, Ok(1..)) {
                        return;
                    }
                    let _ = tx.send(());
                    if let Some((status, body, stalled)) = reply {
                        let response = format!(
                            "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(), if stalled { "" } else { body }
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        if !stalled {
                            return;
                        }
                    }
                    std::future::pending::<()>().await;
                    drop(socket);
                });
            }
        });
        Self {
            url,
            connections,
            reply,
            accepted,
            task,
        }
    }

    pub fn provider(&self) -> Provider {
        Provider::for_test(&self.url, "test-model")
            .with_timeouts_for_test(Duration::from_millis(100), Duration::from_millis(100))
    }

    /// For an endpoint that answers at once: on a busy computer even that can
    /// take longer than the short limit of [`Self::provider`].
    pub fn patient_provider(&self) -> Provider {
        let limit = Duration::from_secs(60);
        Provider::for_test(&self.url, "test-model").with_timeouts_for_test(limit, limit)
    }

    pub async fn request_seen(&mut self) {
        tokio::time::timeout(Duration::from_secs(2), self.accepted.recv())
            .await
            .unwrap()
            .unwrap();
    }

    pub async fn read_request(&mut self) {
        self.accepted
            .recv()
            .await
            .expect("HTTP fixture stopped reading");
    }

    pub fn respond(&self, status: u16, body: &'static str, stalled: bool) {
        *self.reply.lock().unwrap() = Some((status, body, stalled));
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
const VALID: &str = r#"{"model":"test-model","data":[{"embedding":[1,0]}]}"#;

#[tokio::test(start_paused = true)]
async fn reused_loopback_port_does_not_inherit_the_previous_fixtures_open_circuit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    // Reserve the address throughout to force reuse without racing the kernel
    // for a free port. Leave behind the state of a fixture that opened its circuit.
    let old_url = endpoint_url(listener.local_addr().unwrap());
    let old_circuit = Circuit::for_endpoint(&old_url);
    for _ in 0..3 {
        Attempt::claim(&old_circuit).unwrap().failure();
    }
    assert!(Attempt::claim(&old_circuit).is_none());
    drop(old_circuit);

    let server = Endpoint::serve(listener);
    server.respond(200, VALID, false);
    let provider = server.provider();
    let result = without_auto_advance(
        "HTTP to a new fixture on a reused port",
        provider.embed_search_query_traced("query"),
    )
    .await;
    assert_eq!(result, (Some(vec![1.0, 0.0]), "ok"));
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn three_serial_hangs_open_the_circuit_across_provider_reconstruction() {
    let mut server = Endpoint::hanging().await;
    let provider = server.provider();
    without_auto_advance("three timed-out HTTP requests", async {
        for _ in 0..3 {
            let inputs = ["document".into()];
            let request = provider.embed_documents(&inputs);
            tokio::pin!(request);
            tokio::select! {
                () = server.read_request() => {},
                _ = &mut request => panic!("a hanging request returned before reaching the endpoint"),
            }
            tokio::time::advance(Duration::from_millis(101)).await;
            assert!(request.await.is_none());
        }
    })
    .await;
    assert_eq!(server.connections.load(Ordering::SeqCst), 3);
    drop(provider);
    let rebuilt = Provider::from_tiers(
        &json!({"embedding": {"provider": "openai-compatible", "endpoint": format!("{}/", server.url), "model": "other-model"}}),
        &json!({}), Path::new("unused")
    ).unwrap();
    // Admission on an already-open circuit returns without polling HTTP.
    let fourth = rebuilt.embed_query("fourth");
    tokio::pin!(fourth);
    assert_eq!(
        futures_util::poll!(&mut fourth),
        std::task::Poll::Ready(None)
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 3);
    let other = Endpoint::hanging().await;
    other.respond(200, VALID, false);
    let answer = without_auto_advance(
        "HTTP to a different endpoint",
        other.provider().embed_query("another endpoint"),
    )
    .await;
    assert!(answer.is_some());
}

#[tokio::test]
async fn caller_cancellation_is_not_an_endpoint_failure() {
    let mut server = Endpoint::hanging().await;
    let provider = server
        .provider()
        .with_timeouts_for_test(Duration::from_secs(2), Duration::from_secs(2));
    for _ in 0..3 {
        let pending = provider.embed_search_query("cancelled");
        tokio::pin!(pending);
        tokio::select! {
            _ = server.request_seen() => {},
            _ = &mut pending => panic!("hanging endpoint returned before caller cancellation"),
        }
        // The caller drops its future here, after the endpoint saw the request.
    }
    server.respond(200, VALID, false);
    assert_eq!(
        provider.embed_query("still admitted").await,
        Some(vec![1.0, 0.0])
    );
    assert_eq!(server.connections.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn rate_limits_including_stalled_bodies_are_not_endpoint_failures() {
    let server = Endpoint::hanging().await;
    let provider = server.provider();
    for stalled in [false, true] {
        server.respond(429, "rate limited", stalled);
        for _ in 0..3 {
            assert!(provider.embed_query("rate limited").await.is_none());
        }
    }
    server.respond(200, VALID, false);
    assert!(provider.embed_query("still admitted").await.is_some());
    assert_eq!(server.connections.load(Ordering::SeqCst), 7);
}

#[tokio::test]
async fn http_body_and_data_failures_all_trip_the_breaker() {
    for (status, body, stalled) in [
        // An invalid HTTP status makes reqwest report a transport error.
        (0, "", false),
        (500, "server error", false),
        (400, "a refused search query", false),
        (200, "", false),
        (200, "not json", false),
        (
            200,
            r#"{"model":"substituted","data":[{"embedding":[1]}]}"#,
            false,
        ),
        (200, "{}", false),
        (200, r#"{"data":[]}"#, false),
        (200, r#"{"data":[{"embedding":[]}]}"#, false),
        (200, r#"{"data":[{"embedding":["invalid"]}]}"#, false),
        (200, r#"{"data":[{"embedding":[1e99]}]}"#, false),
        (
            200,
            r#"{"data":[{"index":0,"embedding":[1]},{"index":0,"embedding":[1]}]}"#,
            false,
        ),
        (
            200,
            r#"{"data":[{"index":0,"embedding":[1]},{"embedding":[1]}]}"#,
            false,
        ),
        (200, r#"{"data":[{"index":2,"embedding":[1]}]}"#, false),
        (200, VALID, true),
    ] {
        let server = Endpoint::hanging().await;
        server.respond(status, body, stalled);
        let provider = server.provider();
        for _ in 0..4 {
            assert!(provider.embed_query("failure").await.is_none());
        }
        assert_eq!(
            server.connections.load(Ordering::SeqCst),
            3,
            "{status}: {body}"
        );
    }
}

/// Upkeep sends stored texts again one at a time when the endpoint refuses a
/// request for its content, so only that refusal is told apart, and it never
/// counts against the endpoint.
#[tokio::test]
async fn only_a_refusal_of_the_texts_themselves_is_told_apart() {
    for (status, refused) in [
        (400, true),
        (413, true),
        (422, true),
        (401, false),
        (403, false),
        (404, false),
        (429, false),
        (500, false),
    ] {
        let server = Endpoint::hanging().await;
        server.respond(status, "no", false);
        let provider = server.patient_provider();
        assert_eq!(
            provider.try_embed_documents(&["text".into()]).await,
            Err(if refused {
                DocumentsFailure::Refused
            } else {
                DocumentsFailure::Failed
            }),
            "{status}"
        );
    }
    let server = Endpoint::hanging().await;
    server.respond(422, "too long", false);
    let provider = server.patient_provider();
    for _ in 0..4 {
        assert_eq!(
            provider.try_embed_documents(&["text".into()]).await,
            Err(DocumentsFailure::Refused)
        );
    }
    server.respond(200, VALID, false);
    assert!(provider.embed_query("still admitted").await.is_some());
}

/// Endpoints answer 404 for a model name they don't know. The log names the
/// status of such an answer and nothing the endpoint wrote. A request without
/// an answer has none to name.
#[tokio::test]
async fn a_failed_request_is_logged_with_the_status_the_endpoint_gave() {
    for (status, named) in [
        (401, Some("status=401")),
        (403, Some("status=403")),
        (404, Some("status=404")),
        (500, Some("status=500")),
        // An invalid HTTP status makes reqwest report a transport error.
        (0, None),
    ] {
        let logs = crate::test_log::capture();
        let server = Endpoint::hanging().await;
        server.respond(status, "the endpoint's own words", false);
        let provider = server.patient_provider();
        let _ = provider.try_embed_documents(&["text".into()]).await;
        let text = logs.text();
        assert_eq!(
            logs.count("ck-mc: embedding failed or timed out"),
            1,
            "{text}"
        );
        assert_eq!(
            logs.count("status="),
            usize::from(named.is_some()),
            "{text}"
        );
        assert!(named.is_none_or(|named| text.contains(named)), "{text}");
        assert_eq!(logs.count("own words"), 0, "{text}");
    }
}

/// A refusal is logged with its status, not as a failure or a timeout, and
/// once for a model and hour however many requests it takes.
#[tokio::test]
async fn a_refusal_is_logged_with_its_status_once_an_hour() {
    let logs = crate::test_log::capture();
    let server = Endpoint::hanging().await;
    server.respond(422, "too long", false);
    let provider = server.patient_provider();
    for _ in 0..3 {
        let _ = provider.try_embed_documents(&["text".into()]).await;
    }
    let line = "ck-mc: the embedding endpoint refused a request for its content";
    assert_eq!(logs.count(line), 1, "{}", logs.text());
    assert_eq!(logs.count("status=422"), 1, "{}", logs.text());
    assert_eq!(logs.count("failed or timed out"), 0, "{}", logs.text());

    let now = Instant::now();
    let due = |model: &str, seconds| {
        refusal_line_due(model.to_owned(), now + Duration::from_secs(seconds))
    };
    assert!(due("test:refusal-a", 0));
    assert!(!due("test:refusal-a", 3599));
    assert!(due("test:refusal-b", 3599), "each model has its own hour");
    assert!(due("test:refusal-a", 3600));
}
