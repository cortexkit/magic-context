use super::*;
use crate::client::ClientError;
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Head, ReadPage, Role};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use std::sync::Mutex;

#[derive(Default)]
struct Client {
    reads: Mutex<Vec<ReadRequest>>,
    fail_at: Option<usize>,
    refusal: Option<ClientError>,
}

impl RunnerClient for Client {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        let mut reads = self.reads.lock().unwrap();
        reads.push(request.clone());
        if self.fail_at == Some(reads.len()) {
            return Err(ClientError::new("connection lost"));
        }
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        let Select::Tags { tags } = request.select else {
            panic!("expected a tag read");
        };
        // Reverse each reply to distinguish reply order from input-name order.
        let entries = tags.into_iter().rev().map(entry).collect();
        Ok(ReadPage::new(entries, Head::new()))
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

    async fn send_child(
        &self,
        _: &crate::client::Child,
        _: SendRequest,
    ) -> Result<SendReply, ClientError> {
        unreachable!()
    }

    async fn child_result(
        &self,
        _: &crate::client::Child,
        _: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        unreachable!()
    }
}

fn entry(tag: u64) -> Entry {
    let mut part = Part::new("p", PartBody::Text { text: "raw".into() });
    part.tag = Some(tag);
    Entry::new(tag, format!("m{tag}"), Role::Assistant, tag, vec![part])
}

async fn assert_tag_batches(count: u64, sizes: &[usize]) {
    let client = Client::default();
    let session = SessionRef::new("test", "mock", "s1");
    let tags: Vec<_> = (1..=count).collect();
    let entries = by_tags(&client, &session, tags.clone(), Limits::default())
        .await
        .unwrap();
    let reads = client.reads.lock().unwrap();
    assert_eq!(reads.len(), sizes.len(), "request count for {count} tags");
    let mut offset = 0;
    for (read, size) in reads.iter().zip(sizes) {
        let expected = ReadRequest::new(
            Select::Tags {
                tags: tags[offset..offset + size].to_vec(),
            },
            Detail::Full,
        );
        assert_eq!(
            serde_json::to_vec(read).unwrap(),
            serde_json::to_vec(&expected).unwrap(),
            "unchanged request bytes for {count} tags at {offset}"
        );
        offset += size;
    }
    assert_eq!(offset, tags.len());
    let expected: Vec<_> = tags
        .chunks(256)
        .flat_map(|chunk| chunk.iter().rev().copied())
        .collect();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.ordinal)
            .collect::<Vec<_>>(),
        expected,
        "entries retain each reply's order, then request order"
    );
}

#[tokio::test]
async fn by_tags_zero_names_sends_no_request() {
    assert_tag_batches(0, &[]).await;
}

#[tokio::test]
async fn by_tags_one_name_keeps_request_bytes() {
    assert_tag_batches(1, &[1]).await;
}

#[tokio::test]
async fn by_tags_256_names_keeps_request_bytes() {
    assert_tag_batches(256, &[256]).await;
}

#[tokio::test]
async fn by_tags_257_names_splits_requests() {
    assert_tag_batches(257, &[256, 1]).await;
}

#[tokio::test]
async fn by_tags_1000_names_splits_requests() {
    assert_tag_batches(1000, &[256, 256, 256, 232]).await;
}

#[tokio::test]
async fn by_tags_error_on_second_of_three_requests_fails_the_read() {
    let client = Client {
        fail_at: Some(2),
        ..Default::default()
    };
    let error = by_tags(
        &client,
        &SessionRef::new("test", "mock", "s1"),
        (1..=513).collect(),
        Limits::default(),
    )
    .await
    .expect_err("a successful first batch must not hide a failed second batch");
    assert_eq!(
        error,
        format!("session.read: {:?}", ClientError::new("connection lost"))
    );
    let reads = client.reads.lock().unwrap();
    assert_eq!(reads.len(), 2, "the third batch must not be sent");
    for (read, tags) in reads.iter().zip([1..=256, 257..=512]) {
        assert_eq!(
            serde_json::to_value(read).unwrap(),
            serde_json::to_value(ReadRequest::new(
                Select::Tags {
                    tags: tags.collect()
                },
                Detail::Full,
            ))
            .unwrap()
        );
    }
}

/// The log names one failed read, and no text of the runner's error.
pub(crate) fn assert_one_failure(log: &str, purpose: &str, code: &str, class: &str) {
    let lines: Vec<_> = log
        .lines()
        .filter(|line| line.contains("a transcript read failed"))
        .collect();
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines[0];
    assert!(line.contains("WARN") && line.contains("session="), "{line}");
    for (field, value) in [("purpose", purpose), ("code", code), ("class", class)] {
        assert!(line.contains(&format!("{field}=\"{value}\"")), "{line}");
    }
    assert!(!line.contains("unavailable"), "{line}");
}

struct Pages(Mutex<Vec<Option<Result<ReadPage, ClientError>>>>);

impl EntryReader for Pages {
    async fn read_entries(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        let next = self.0.lock().unwrap().remove(0);
        match next {
            Some(answer) => answer,
            None => std::future::pending().await,
        }
    }
}

async fn read_logged(
    pages: Vec<Option<Result<ReadPage, ClientError>>>,
) -> (Option<Result<Vec<Entry>, String>>, String) {
    let log = crate::test_log::capture();
    let read = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        full_range(
            &Pages(Mutex::new(pages)),
            &SessionRef::new("test", "mock", "s1"),
            3,
            9,
            Limits::default(),
            Purpose::SummaryChunk,
            |_| false,
        ),
    )
    .await
    .ok();
    (read, log.text())
}

#[tokio::test(start_paused = true)]
async fn a_failed_range_read_is_logged_once_with_its_range_and_class() {
    for (code, class) in [
        (Some("transient"), "transient"),
        (Some("invalid_params"), "permanent"),
        (Some("numbers_unknown"), "permanent"),
        (Some("account_limit_exhausted"), "wait"),
        (Some("a_later_code"), "unknown"),
        (None, "no_answer"),
    ] {
        let mut first = ReadPage::new(vec![entry(3)], Head::new());
        first.next_after = Some(3);
        let error = code.map_or_else(
            || ClientError::unanswered("read unavailable"),
            |code| ClientError::refused(code, "read unavailable"),
        );
        let (read, log) = read_logged(vec![Some(Ok(first)), Some(Err(error))]).await;
        assert!(read.unwrap().is_err());
        assert_one_failure(&log, "summary_chunk", code.unwrap_or("none"), class);
        assert!(log.contains("from=3 until=9"), "{log}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_finished_or_cancelled_range_read_logs_nothing() {
    let page = ReadPage::new(vec![entry(3)], Head::new());
    let (read, log) = read_logged(vec![Some(Ok(page))]).await;
    assert!(read.unwrap().is_ok());
    assert_eq!(log, "");
    let (read, log) = read_logged(vec![None]).await;
    assert!(read.is_none(), "the read was dropped while it waited");
    assert_eq!(log, "");
}

/// A refusal that names a retry time starts a wait, which has its own line,
/// and the reads that wait refuses never reach the runner.
#[tokio::test(start_paused = true)]
async fn a_read_wait_keeps_one_line_for_every_read_it_refuses() {
    let mut refusal = ClientError::refused("transient", "read unavailable");
    refusal.detail = Some(serde_json::json!({"cause": "index_mismatch", "retry_after_ms": 1000}));
    let client = Client {
        refusal: Some(refusal),
        ..Default::default()
    };
    let wait = ReadWait::default();
    let log = crate::test_log::capture();
    for _ in 0..2 {
        assert!(full_range(
            &wait.reader(&client),
            &SessionRef::new("test", "mock", "s1"),
            1,
            2,
            Limits::default(),
            Purpose::PublicationCheck,
            |_| false,
        )
        .await
        .is_err());
    }
    assert_eq!(client.reads.lock().unwrap().len(), 1);
    let log = log.text();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("waiting to retry a runner read"), "{log}");
}

/// Thalamus's `compaction-undo-v1` bodies (an undo behind
/// the cut, a stale window, and an apply_view refusal under a code this
/// contract version doesn't name) decode through ck-mc's own types.
#[test]
fn thalamus_compaction_undo_v1_decode() {
    use cortexkit_role_compaction::notice::{Event, NoticeRequest};
    use cortexkit_role_compaction::view::{ApplyViewAnswer, ViewRefusal};
    use sha2::{Digest, Sha256};
    let files: [(&str, &[u8]); 3] = [
        (
            "a-undo-notice.json",
            include_bytes!("../testdata/compaction-undo-v1/a-undo-notice.json"),
        ),
        (
            "b-stale-window-notice.json",
            include_bytes!("../testdata/compaction-undo-v1/b-stale-window-notice.json"),
        ),
        (
            "c-apply-view-edit-before-cut.json",
            include_bytes!("../testdata/compaction-undo-v1/c-apply-view-edit-before-cut.json"),
        ),
    ];
    let sums = include_str!("../testdata/compaction-undo-v1/SHA256SUMS");
    for (name, bytes) in files {
        let line = format!("{:x}  {name}", Sha256::digest(bytes));
        assert!(sums.lines().any(|sum| sum == line), "{name}");
    }
    let undo: NoticeRequest = serde_json::from_slice(files[0].1).unwrap();
    assert!(undo
        .events
        .iter()
        .any(|event| matches!(event, Event::TranscriptChanged { from_ordinal: 16 })));
    assert!(undo.events.iter().any(|event| matches!(
        event,
        Event::ViewRefused { version: 2, refusal: ViewRefusal::UnknownMessage { mid } } if mid == "msg_00000017"
    )));
    let stale: NoticeRequest = serde_json::from_slice(files[1].1).unwrap();
    assert!(stale.events.iter().any(|event| matches!(
        event,
        Event::ViewRefused {
            version: 3,
            refusal: ViewRefusal::UnknownPart { .. }
        }
    )));
    let refused: ApplyViewAnswer = serde_json::from_slice(files[2].1).unwrap();
    let ApplyViewAnswer::Refused { refusal } = refused else {
        panic!("not a refusal: {refused:?}")
    };
    println!("edit_before_cut decodes as {refusal:?}");
}
