use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use rusqlite::params;

use crate::context_db::ContextDb;

/// An embeddings endpoint answering one vector per input, counting
/// requests and the inputs they carried.
pub async fn endpoint() -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    endpoint_refusing(400, |_| false).await
}

/// [`endpoint`], answering `status` to a request that carries a text
/// `refused` names.
pub async fn endpoint_refusing(
    status: u16,
    refused: impl Fn(&str) -> bool + Send + 'static,
) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (requests, inputs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (request_count, input_count) = (Arc::clone(&requests), Arc::clone(&inputs));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut chunk = [0u8; 8192];
            let body = loop {
                let read = socket.read(&mut chunk).await.unwrap_or(0);
                if read == 0 {
                    break None;
                }
                raw.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                let Some(end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_lowercase()
                            .strip_prefix("content-length:")
                            .map(str::to_owned)
                    })
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if raw.len() >= end + 4 + length {
                    break Some(text[end + 4..].to_owned());
                }
            };
            let Some(body) = body else { continue };
            let request: serde_json::Value = serde_json::from_str(&body).unwrap();
            let count = request["input"].as_array().map_or(0, Vec::len);
            request_count.fetch_add(1, Ordering::SeqCst);
            input_count.fetch_add(count, Ordering::SeqCst);
            let refuse = request["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|text| refused(text.as_str().unwrap()));
            if refuse {
                let response = format!(
                    "HTTP/1.1 {status} No\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = socket.write_all(response.as_bytes()).await;
                continue;
            }
            let data: Vec<_> = (0..count)
                .map(|index| serde_json::json!({"index": index, "embedding": [1.0, index as f64]}))
                .collect();
            let body = serde_json::json!({"model": "mock-embed", "data": data}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{address}"), requests, inputs)
}

pub fn add_memory(db: &ContextDb, project: &str, content: &str, status: &str) -> i64 {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash, status, \
             first_seen_at, created_at, updated_at, last_seen_at) \
             VALUES ('project', ?1, 'swe:architecture', 'ARCHITECTURE', ?2, ?3, ?4, 1, 1, 1, 1)",
            params![project, content, format!("hash:{content}"), status],
        )
        .unwrap();
        conn.last_insert_rowid()
    })
}
