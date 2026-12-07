//! Entorhinal's recorded `catalog.read_member` exchanges through the
//! module's real reader: the requests it sends, byte for byte, and what its
//! loader makes of each recorded answer.

use std::sync::{Arc, Mutex};

use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use serde_json::Value;

use super::*;
use crate::client::{Child, ClientError, EntorhinalRefusal};
use crate::memory_profile::fetch::{Failure, Loader, PackId, PackRef, MAX_FILE_BYTES};
use crate::memory_profile::pack_fixtures::far;
use crate::memory_profile::sha256;

/// One recorded exchange of `file` (in the tracked copy of Entorhinal's
/// `catalog-member-v1`), by its case name.
fn recorded(file: &str, case: &str) -> Value {
    let text = match file {
        "records.json" => {
            include_str!("../../testdata/entorhinal-catalog/catalog-member-v1/records.json")
        }
        "manifest-check.json" => {
            include_str!("../../testdata/entorhinal-catalog/catalog-member-v1/manifest-check.json")
        }
        "manifest-mismatch.json" => include_str!(
            "../../testdata/entorhinal-catalog/catalog-member-v1/manifest-mismatch.json"
        ),
        other => panic!("no sample {other}"),
    };
    let records: Vec<Value> = serde_json::from_str(text).unwrap();
    records.into_iter().find(|r| r["case"] == case).unwrap()
}

fn request(record: &Value) -> &str {
    record["request_bytes"].as_str().unwrap()
}

/// A link to Entorhinal that answers exactly one recorded exchange: it
/// checks the module sent the recorded request, byte for byte, and answers
/// the recorded reply, a refusal as the transport delivers one.
#[derive(Clone)]
struct Recorded {
    record: Value,
    calls: Arc<Mutex<Vec<String>>>,
}

impl RunnerClient for Recorded {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Err(ClientError::new("no transcript here"))
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        Err(ClientError::new("no views here"))
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Err(ClientError::new("no views here"))
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("no sends here"))
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        Err(ClientError::new("no sends here"))
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        Err(ClientError::new("no runs here"))
    }

    async fn catalog_call(&self, body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let body = String::from_utf8(body).unwrap();
        self.calls.lock().unwrap().push(body.clone());
        assert_eq!(body, request(&self.record), "the recorded request");
        let reply = self.record["reply_bytes"].as_str().unwrap();
        if self.record["outcome"] == "response" {
            return Some(Ok(reply.as_bytes().to_vec()));
        }
        let refusal: Value = serde_json::from_str(reply).unwrap();
        Some(Err(EntorhinalRefusal {
            code: refusal["code"].as_str().unwrap().to_owned(),
            message: refusal["message"].as_str().unwrap().to_owned(),
            detail: Some(refusal["detail"].clone()).filter(|detail| !detail.is_null()),
        }))
    }
}

/// The pack the recorded `ck.json` read was for: its archive, and a
/// manifest hash given by `manifest_sha256`.
fn pack(record: &Value, manifest_sha256: String) -> PackRef {
    let request: Value = serde_json::from_str(request(record)).unwrap();
    PackRef {
        id: PackId {
            name: "@example/brief".to_owned(),
            version: "1.0.0".to_owned(),
            manifest_sha256,
        },
        archive_sha256: request["params"]["archive_sha256"]
            .as_str()
            .unwrap()
            .to_owned(),
    }
}

#[test]
fn the_modules_requests_are_the_recorded_ones() {
    let archive = "59637727dea3f3f68ef236d9a8b640a33a2c36f48e478013ca2e794ae01a148d";
    let first_page =
        |path| serde_json::to_string(&member_request(archive, path, 0, MAX_FILE_BYTES)).unwrap();
    assert_eq!(
        first_page("ck.json"),
        request(&recorded("manifest-check.json", "manifest_during_check"))
    );
    assert_eq!(
        first_page("ck.json"),
        request(&recorded(
            "manifest-mismatch.json",
            "manifest_digest_mismatch"
        ))
    );
    assert_eq!(
        first_page("guides/brief.md"),
        request(&recorded("records.json", "whole_member"))
    );
    assert_eq!(
        serde_json::to_string(&member_request(archive, "guides/brief.md", 5, 2)).unwrap(),
        request(&recorded("records.json", "member_chunk"))
    );
}

async fn load(record: Value, manifest_sha256: Option<String>) -> (Failure, Vec<String>) {
    let calls = Arc::default();
    let client = Recorded {
        record: record.clone(),
        calls: Arc::clone(&calls),
    };
    let served = decode(record["reply_bytes"].as_str().unwrap().as_bytes());
    let digest = manifest_sha256
        .or_else(|| served.as_ref().ok().map(|chunk| sha256(&chunk.bytes)))
        .unwrap_or_else(|| "0".repeat(64));
    let loader: Arc<Loader> = Arc::default();
    let failure = loader
        .get(
            Arc::new(EntorhinalPacks::new(Arc::new(client))),
            &pack(&record, digest),
            &[],
            far(),
        )
        .await
        .unwrap_err();
    let calls = calls.lock().unwrap().clone();
    (failure, calls)
}

#[tokio::test(start_paused = true)]
async fn a_served_manifest_is_hashed_and_parsed_by_the_loader() {
    let record = recorded("manifest-check.json", "manifest_during_check");
    let chunk = decode(record["reply_bytes"].as_str().unwrap().as_bytes()).unwrap();
    assert_eq!((chunk.offset, chunk.total), (0, 398));
    assert_eq!(chunk.bytes.len(), 398);
    // Its hash matches, so the loader parses it: a skill's manifest, which
    // the memory pack schema refuses. One read, of ck.json; no listed file
    // is read.
    let (failure, calls) = load(record.clone(), None).await;
    assert_eq!(failure.code, "profile_schema_invalid", "{failure:?}");
    assert_eq!(calls.len(), 1);
    // The same bytes under another pin's hash are never parsed.
    let (failure, calls) = load(record, Some("1".repeat(64))).await;
    assert_eq!(failure.code, "manifest_hash_mismatch");
    assert_eq!(calls.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_refused_manifest_means_the_pack_is_not_served_and_is_not_retried() {
    for (file, case, code) in [
        (
            "manifest-mismatch.json",
            "manifest_digest_mismatch",
            "blob_corrupt",
        ),
        (
            "records.json",
            "catalog_consumer_required",
            "catalog_consumer_required",
        ),
    ] {
        let mut record = recorded(file, case);
        if case == "catalog_consumer_required" {
            // The recorded refusal is for a file; the module's first read
            // is always `ck.json`.
            let request = request(&record).replace("guides/brief.md", "ck.json");
            record["request_bytes"] = Value::String(request);
        }
        assert_eq!(
            decode(record["reply_bytes"].as_str().unwrap().as_bytes()),
            Err(ReadError::Refused(code.to_owned()))
        );
        let (failure, calls) = load(record, None).await;
        assert_eq!(failure.code, code);
        assert!(!failure.retried, "{code} is final");
        assert_eq!(
            failure.reason,
            format!("@example/brief 1.0.0: reading ck.json through Entorhinal failed ({code})")
        );
        assert_eq!(calls.len(), 1, "{code}: one read, nothing parsed");
    }
}

#[test]
fn a_reply_that_repeats_a_key_or_carries_both_answers_is_no_answer() {
    let served = recorded("records.json", "whole_member")["reply_bytes"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(decode(served.as_bytes()).is_ok());
    for reply in [
        served.replacen(r#""total":"#, r#""total":1,"total":"#, 1),
        served.replacen(r#"{"result""#, r#"{"result":{},"result""#, 1),
        served.replacen('{', r#"{"code":"member_not_found","#, 1),
    ] {
        assert_ne!(reply, served);
        assert_eq!(
            decode(reply.as_bytes()),
            Err(ReadError::NotAnswering),
            "{reply}"
        );
    }
}
