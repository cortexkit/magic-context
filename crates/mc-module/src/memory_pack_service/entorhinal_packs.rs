//! Memory pack bytes read from Entorhinal's catalog with
//! `catalog.read_member`, on this module's own route ([`RunnerClient::catalog_call`]).

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::client::RunnerClient;
use crate::memory_profile::fetch::{Chunk, PackSource, ReadError};

/// How long one read may take, wait for the connection included.
pub(crate) const READ_DEADLINE: Duration = crate::memory_context::DEADLINE;

/// Entorhinal as the source of pack bytes.
pub(crate) struct EntorhinalPacks<C> {
    client: Arc<C>,
}

impl<C> EntorhinalPacks<C> {
    pub(crate) fn new(client: Arc<C>) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl<C: RunnerClient + Send + Sync + 'static> PackSource for EntorhinalPacks<C> {
    async fn member(
        &self,
        archive_sha256: &str,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, ReadError> {
        let body = serde_json::to_vec(&member_request(archive_sha256, path, offset, length))
            .expect("a read request is JSON");
        let answer = match tokio::time::timeout(READ_DEADLINE, self.client.catalog_call(body)).await
        {
            Ok(Some(Ok(bytes))) => decode(&bytes),
            Ok(Some(Err(refusal)))
                if !matches!(refusal.code.as_str(), "unknown_module" | "unknown_method") =>
            {
                Err(ReadError::Refused(refusal.code))
            }
            _ => Err(ReadError::NotAnswering),
        };
        if matches!(&answer, Err(ReadError::Refused(code)) if code == "catalog_consumer_required") {
            tracing::warn!(
                target: "mc_module::memory_profile::entorhinal_packs",
                "ck-mc: memory pack: Entorhinal does not admit this module's catalog reads; the module does not declare the memory-pack consumer capability or its route is not stamped as the module"
            );
        }
        answer
    }
}

/// The `catalog.read_member` request for `length` bytes of `path` from
/// `offset`. A first page names neither: Entorhinal then serves from the
/// start up to its page size, which is [`crate::memory_profile::fetch::MAX_FILE_BYTES`], the
/// most any file of a pack may have, and the module checks the length it
/// gets against what it expects either way.
pub(crate) fn member_request(archive_sha256: &str, path: &str, offset: u64, length: u64) -> Value {
    if offset == 0 {
        return json!({
            "method": "catalog.read_member",
            "params": {"archive_sha256": archive_sha256, "path": path},
        });
    }
    json!({
        "method": "catalog.read_member",
        "params": {
            "archive_sha256": archive_sha256,
            "path": path,
            "offset": offset,
            "length": length,
        },
    })
}

/// Entorhinal's answer: `{"result": {bytes, offset, total}}` with the bytes
/// in standard base64, or a refusal `{code, message, detail?}`. Anything
/// else is no answer: a reply that is not strict JSON (one that repeats a
/// key), or one that carries both a result and a refusal.
pub(crate) fn decode(reply: &[u8]) -> Result<Chunk, ReadError> {
    let Ok(reply) = crate::strict_json::from_slice(reply) else {
        return Err(ReadError::NotAnswering);
    };
    if reply.get("result").is_some() && reply.get("code").is_some() {
        return Err(ReadError::NotAnswering);
    }
    if let Some(result) = reply.get("result") {
        let bytes = result["bytes"]
            .as_str()
            .and_then(|bytes| base64::engine::general_purpose::STANDARD.decode(bytes).ok());
        return match (bytes, result["offset"].as_u64(), result["total"].as_u64()) {
            (Some(bytes), Some(offset), Some(total)) => Ok(Chunk {
                bytes,
                offset,
                total,
            }),
            _ => Err(ReadError::NotAnswering),
        };
    }
    match reply["code"].as_str() {
        Some("unknown_module" | "unknown_method") | None => Err(ReadError::NotAnswering),
        Some(code) => Err(ReadError::Refused(code.to_owned())),
    }
}

#[cfg(test)]
#[path = "entorhinal_packs_tests.rs"]
mod tests;
