use super::{
    params, Budget, ContextDb, DrainReport, Duration, Instant, OptionalExtension, Provider,
};
use std::sync::{Arc, Mutex};

pub const CURSOR_STEP: usize = super::CURSOR_STEP;

pub async fn drain_for_test(
    db: &ContextDb,
    project: &str,
    provider: &Provider,
    clock: &(impl Fn() -> i64 + Sync),
    owned: &(impl Fn() -> Vec<(String, String)> + Sync),
    (summaries, time): (usize, Duration),
    now: impl Fn() -> std::time::Instant,
) -> Option<DrainReport> {
    super::drain(
        db,
        project,
        provider,
        clock,
        owned,
        Budget { summaries, time },
        || Instant::from_std(now()),
    )
    .await
}

pub async fn embed_for_test(
    db: &ContextDb,
    project: &str,
    provider: &Provider,
    clock: &(impl Fn() -> i64 + Sync),
    owned: &(impl Fn() -> Vec<(String, String)> + Sync),
) -> Option<DrainReport> {
    super::embed(db, project, provider, clock, owned).await
}

pub fn database() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| conn.execute(
        "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state(id, watermark_rowid, completed) VALUES (1, 0, 1)", [],
    ).unwrap());
    (dir, db)
}

pub fn compartment(db: &ContextDb, session: &str, content: &str) -> i64 {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO compartments(session_id, harness, sequence, start_message, end_message, title, p1, content, created_at)
             VALUES (?1, 'opencode', 1, 1, 3, 'History', ?2, ?2, 1)", params![session, content],
        ).unwrap();
        conn.last_insert_rowid()
    })
}

pub type DuringRequest = Box<dyn FnMut() + Send>;

pub async fn endpoint(mut action: DuringRequest) -> (Provider, Arc<Mutex<Vec<Vec<String>>>>) {
    endpoint_replies(move || {
        action();
        Reply::Complete
    })
    .await
}

pub enum Reply {
    Complete,
    Empty,
    RateLimited,
    /// As an endpoint answers a text over its input limit.
    TooLong,
}

pub async fn endpoint_replies(
    mut reply: impl FnMut() -> Reply + Send + 'static,
) -> (Provider, Arc<Mutex<Vec<Vec<String>>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = Provider::for_test(
        &format!("http://{}", listener.local_addr().unwrap()),
        "mock-embed",
    );
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let captured = inputs.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut bytes = Vec::new();
            let body = loop {
                let mut chunk = [0; 8192];
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0);
                bytes.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&bytes);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|s| s.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break bytes[end + 4..end + 4 + length].to_vec();
                    }
                }
            };
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let texts: Vec<String> = serde_json::from_value(request["input"].clone()).unwrap();
            assert_eq!(request["model"], "mock-embed");
            let count = texts.len();
            captured.lock().unwrap().push(texts);
            let (status, data) = match reply() {
                Reply::Complete => (
                    "200 OK",
                    (0..count)
                        .map(|index| serde_json::json!({"index": index, "embedding": [3.0, 4.0]}))
                        .collect::<Vec<_>>(),
                ),
                Reply::Empty => ("200 OK", Vec::new()),
                Reply::RateLimited => ("429 Too Many Requests", Vec::new()),
                Reply::TooLong => ("400 Bad Request", Vec::new()),
            };
            let body = serde_json::json!({"model": "mock-embed", "data": data}).to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (provider, inputs)
}
pub fn row_dump(db: &ContextDb, id: i64) -> Vec<String> {
    db.with_connection(|conn| {
        conn.prepare("SELECT json_array(id, compartment_id, session_id, project_path, harness, window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, hex(vector), created_at) FROM compartment_chunk_embeddings WHERE compartment_id = ?1 ORDER BY id").unwrap()
            .query_map([id], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    })
}

/// The stretches of summary ids the project's stored position counts as looked
/// at, the highest first; none without a position.
pub fn looked(db: &ContextDb, project: &str) -> Vec<(i64, i64)> {
    let value: Option<String> = db.with_connection(|conn| {
        conn.query_row(
            "SELECT value FROM schema_migrations_meta WHERE key = ?1",
            [format!("ck_mc_chunk_cursor:newest:{project}")],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
    });
    value.map_or_else(Vec::new, |value| {
        let value: serde_json::Value = serde_json::from_str(&value).unwrap();
        serde_json::from_value(value["looked"].clone()).unwrap()
    })
}

/// Forget what the rounds of this project keep in memory, as a restart does.
pub fn restart(db: &ContextDb, project: &str, provider: &Provider) {
    super::ROUNDS.set(db, project, &provider.chunk_model_id(), None);
}
