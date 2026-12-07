//! The list reader against a fake runner: pages split at any byte, a list
//! in one page, the length and checksum checks, a list for other chats, a
//! list that disappears between pages, and a page larger than asked.

use std::sync::Mutex;

use base64::Engine;
use cortexkit_role_compaction::read::{ReadPage, ReadRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use serde_json::Value;

use super::*;
use crate::client::{Child, ClientError};
use crate::harness_switch::ServedBy;

const LIST: &str = include_str!("../../testdata/harness-change-move/forward.json");

/// A runner that serves one list in pages of the given sizes (the last
/// page takes the rest), and can misbehave on purpose.
struct Runner {
    id: &'static str,
    list: Vec<u8>,
    pages: Vec<usize>,
    /// Answer `harness_move_list_gone` from this page on.
    gone_from: Option<usize>,
    /// Put one more byte in the first page than asked for.
    oversize: bool,
    /// How long each page takes to come.
    delay: Option<std::time::Duration>,
    asked: Mutex<Vec<(SessionRef, Value)>>,
}

impl Runner {
    fn new(list: &[u8], pages: &[usize]) -> Self {
        Self {
            id: "list-1",
            list: list.to_vec(),
            pages: pages.to_vec(),
            gone_from: None,
            oversize: false,
            delay: None,
            asked: Mutex::default(),
        }
    }
}

impl RunnerClient for Runner {
    async fn harness_move_list_page(
        &self,
        session: &SessionRef,
        request: Value,
    ) -> Result<Vec<u8>, ClientError> {
        let page = {
            let mut asked = self.asked.lock().unwrap();
            asked.push((session.clone(), request.clone()));
            asked.len() - 1
        };
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        if self.gone_from.is_some_and(|from| page >= from) || request["list_id"] != self.id {
            return Err(ClientError::refused(RUNNER_LIST_GONE, "no such list"));
        }
        let offset = request["offset"].as_u64().unwrap() as usize;
        let limit = request["limit"].as_u64().unwrap() as usize;
        let size = self.pages.get(page).copied().unwrap_or(usize::MAX);
        let mut end = offset.saturating_add(size.min(limit)).min(self.list.len());
        let mut data = self.list[offset..end].to_vec();
        if self.oversize {
            data = vec![b' '; limit + 1];
            end = offset + data.len();
        }
        let next = (end < self.list.len()).then_some(end);
        Ok(serde_json::to_vec(&json!({
            "list_id": self.id,
            "offset": offset,
            "data_base64": base64::engine::general_purpose::STANDARD.encode(&data),
            "next_offset": next,
        }))
        .unwrap())
    }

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
}

fn reference(list: &[u8]) -> ListRef {
    ListRef {
        id: "list-1".into(),
        bytes: list.len() as u64,
        sha256: format!("{:x}", Sha256::digest(list)),
        messages: 6,
        served_by: ServedBy::Source,
    }
}

fn chat() -> SessionRef {
    SessionRef::new("thalamus", "opencode2", "oc-synthetic")
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn pages_split_at_any_byte_are_put_back_together_exactly() {
    let list = LIST.as_bytes();
    for pages in [
        vec![1, 1, 1],
        vec![7, 3, 64, 2],
        vec![list.len() - 1],
        vec![list.len() / 2, 1, 5],
        (0..list.len()).map(|_| 1).collect(),
    ] {
        let runner = Runner::new(list, &pages);
        let read = block_on(read(&runner, &chat(), &reference(list))).unwrap();
        assert_eq!(read, list, "pages {pages:?}");
        // Every request is on the chat's route, asks for the page that
        // follows the last, and never for more than a mebibyte.
        let asked = runner.asked.lock().unwrap();
        let mut offset = 0;
        for (index, (session, request)) in asked.iter().enumerate() {
            assert_eq!(session, &chat());
            assert_eq!(
                request,
                &json!({"list_id": "list-1", "offset": offset, "limit": 1_048_576})
            );
            offset += pages.get(index).copied().unwrap_or(list.len());
        }
        assert!(offset >= list.len());
    }
}

#[test]
fn a_list_in_one_page_is_read_with_one_request() {
    let list = LIST.as_bytes();
    let runner = Runner::new(list, &[]);
    assert_eq!(
        block_on(read(&runner, &chat(), &reference(list))).unwrap(),
        list
    );
    assert_eq!(runner.asked.lock().unwrap().len(), 1);
}

#[test]
fn a_wrong_checksum_or_length_is_a_mismatch() {
    let list = LIST.as_bytes();
    let mut wrong_sum = reference(list);
    wrong_sum.sha256 = format!("{:x}", Sha256::digest(b"another list"));
    let mut short = reference(list);
    short.bytes -= 1;
    let mut long = reference(list);
    long.bytes += 1;
    for (name, wrong) in [("checksum", wrong_sum), ("short", short), ("long", long)] {
        let runner = Runner::new(list, &[100]);
        let refusal = block_on(read(&runner, &chat(), &wrong)).unwrap_err();
        assert_eq!(refusal.code, LIST_MISMATCH, "{name}: {refusal:?}");
    }
}

#[test]
fn a_list_that_disappears_between_pages_is_gone() {
    let list = LIST.as_bytes();
    let mut runner = Runner::new(list, &[100, 100]);
    runner.gone_from = Some(1);
    let refusal = block_on(read(&runner, &chat(), &reference(list))).unwrap_err();
    assert_eq!(refusal.code, LIST_GONE, "{refusal:?}");
    assert_eq!(runner.asked.lock().unwrap().len(), 2);
}

#[test]
fn a_page_larger_than_asked_is_unreadable() {
    let list = LIST.as_bytes();
    let mut runner = Runner::new(list, &[]);
    runner.oversize = true;
    let mut declared = reference(list);
    // Large enough that the length check is not what refuses it.
    declared.bytes = PAGE_LIMIT * 2;
    let refusal = block_on(read(&runner, &chat(), &declared)).unwrap_err();
    assert_eq!(refusal.code, LIST_UNREADABLE, "{refusal:?}");
    assert!(refusal.message.contains("more than"), "{refusal:?}");
}

#[test]
fn a_list_declared_past_the_bound_is_refused_before_any_page() {
    let list = LIST.as_bytes();
    let runner = Runner::new(list, &[]);
    let mut declared = reference(list);
    declared.bytes = LIST_LIMIT + 1;
    let refusal = block_on(read(&runner, &chat(), &declared)).unwrap_err();
    assert_eq!(refusal.code, LIST_UNREADABLE);
    assert!(runner.asked.lock().unwrap().is_empty());
}

fn source() -> Chat {
    Chat {
        harness: "opencode2".into(),
        session: "oc-synthetic".into(),
        runner: "thalamus".into(),
    }
}

fn destination() -> Chat {
    Chat {
        harness: "claude-code".into(),
        session: "cc-synthetic".into(),
        runner: "thalamus-harness".into(),
    }
}

#[test]
fn a_list_parses_only_for_the_chats_the_call_names() {
    let list = LIST.as_bytes();
    let request = parse(list, &source(), &destination()).unwrap();
    assert_eq!(request.session, destination().session_ref());
    let others = [
        (
            Chat {
                session: "oc-other".into(),
                ..source()
            },
            destination(),
        ),
        (
            Chat {
                harness: "pi".into(),
                ..source()
            },
            destination(),
        ),
        (
            source(),
            Chat {
                session: "cc-other".into(),
                ..destination()
            },
        ),
        (
            source(),
            Chat {
                runner: "model-runner".into(),
                ..destination()
            },
        ),
    ];
    for (from, to) in others {
        let refusal = parse(list, &from, &to).unwrap_err();
        assert_eq!(refusal.code, LIST_MISMATCH, "{from:?} -> {to:?}");
    }
    let refusal = parse(b"{\"not\": \"a list\"}", &source(), &destination()).unwrap_err();
    assert_eq!(refusal.code, LIST_UNREADABLE);
    let mut same_name: Value = serde_json::from_str(LIST).unwrap();
    same_name["source_runner_entries"] = false.into();
    let refusal = parse(same_name.to_string().as_bytes(), &source(), &destination()).unwrap_err();
    assert_eq!(refusal.code, LIST_UNREADABLE);
}

/// A runner that serves one byte a second never makes the read last longer
/// than its deadline (paused clock).
#[tokio::test(start_paused = true)]
async fn a_slow_list_read_ends_at_its_deadline() {
    let list = vec![b'x'; 300];
    let mut runner = Runner::new(&list, &vec![1; 300]);
    runner.delay = Some(std::time::Duration::from_secs(1));
    let started = tokio::time::Instant::now();
    let refusal = read(&runner, &chat(), &reference(&list)).await.unwrap_err();
    assert_eq!(started.elapsed(), READ_DEADLINE);
    assert_eq!(refusal.code, LIST_UNREADABLE);
    assert_eq!(refusal.detail, Some(json!({"cause": "deadline"})));
    // The request in flight when the deadline passes may already have gone.
    assert!((120..=121).contains(&runner.asked.lock().unwrap().len()));
}

/// A list that does not end within the page ceiling is refused after
/// exactly that many requests, however small its pages.
#[test]
fn a_list_read_ends_at_its_page_ceiling() {
    let list = vec![b'x'; PAGE_CEILING + 10];
    let runner = Runner::new(&list, &vec![1; PAGE_CEILING + 10]);
    let refusal = block_on(read(&runner, &chat(), &reference(&list))).unwrap_err();
    assert_eq!(refusal.code, LIST_UNREADABLE);
    assert_eq!(refusal.detail, Some(json!({"cause": "page_ceiling"})));
    assert_eq!(runner.asked.lock().unwrap().len(), PAGE_CEILING);
}

/// A runner that does not let this module read the list answers
/// `list_forbidden` with its own code; other refusals stay unreadable.
#[test]
fn a_runner_refusal_of_this_caller_is_forbidden() {
    struct Refusing(&'static str);
    impl RunnerClient for Refusing {
        async fn harness_move_list_page(
            &self,
            _: &SessionRef,
            _: Value,
        ) -> Result<Vec<u8>, ClientError> {
            Err(ClientError::refused(self.0, "refused"))
        }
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
        async fn child_result(
            &self,
            _: &Child,
            _: RunResultRequest,
        ) -> Result<RunResult, ClientError> {
            unreachable!()
        }
    }
    let list = LIST.as_bytes();
    for (code, expected) in [
        // A runner's "not this caller", in either word, is forbidden.
        ("caller_forbidden", LIST_FORBIDDEN),
        ("compaction_not_permitted", LIST_FORBIDDEN),
        ("invalid_params", LIST_UNREADABLE),
    ] {
        let refusal = block_on(read(&Refusing(code), &chat(), &reference(list))).unwrap_err();
        assert_eq!(refusal.code, expected, "{code}");
        assert_eq!(refusal.detail, Some(json!({"cause": code})), "{code}");
    }
}

/// A list that keeps the chat's name is refused when it is parsed, before
/// any store could be opened for it.
#[test]
fn a_list_that_keeps_the_chats_name_is_refused() {
    let mut kept: Value = serde_json::from_str(LIST).unwrap();
    kept["session"] =
        json!({"runner": "thalamus-harness", "harness": "opencode2", "session": "oc-synthetic"});
    let same = Chat {
        runner: "thalamus-harness".into(),
        ..source()
    };
    let refusal = parse(kept.to_string().as_bytes(), &source(), &same).unwrap_err();
    assert_eq!(refusal.code, LIST_UNREADABLE, "{refusal:?}");
    assert_eq!(refusal.detail, Some(json!({"cause": "name_kept"})));
    assert!(refusal
        .message
        .contains("must change the harness or the session name"));
    assert!(refusal.message.contains("rekey-runner"));
}

/// A runner that answers each page with the next raw reply body, passed
/// through the real client's decoder, as the transport does.
struct Bodies(Mutex<std::collections::VecDeque<Vec<u8>>>);

impl RunnerClient for Bodies {
    async fn harness_move_list_page(
        &self,
        _: &SessionRef,
        _: Value,
    ) -> Result<Vec<u8>, ClientError> {
        let body = self.0.lock().unwrap().pop_front().expect("extra page");
        crate::transport::decode_list_page(&body)
    }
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
}

fn bodies(body: Vec<u8>) -> Bodies {
    Bodies(Mutex::new([body].into()))
}

/// Malformed reply bodies are refused, never read as an empty list. The
/// page travels bare on this route (W1.1), so a page wrapped in
/// `{"result": …}`, like any envelope, is not a page.
#[test]
fn malformed_reply_bodies_are_unreadable_not_empty() {
    let list = LIST.as_bytes();
    let full = json!({
        "list_id": "list-1", "offset": 0,
        "data_base64": base64::engine::general_purpose::STANDARD.encode(list),
        "next_offset": null,
    });
    let mut extra = full.clone();
    extra["extra"] = 1.into();
    let empty = json!({"list_id": "list-1", "offset": 0, "data_base64": "", "next_offset": null});
    let invalid_reply = Some(json!({"cause": "invalid_reply"}));
    let cases: Vec<(&str, Vec<u8>, &str, Option<Value>)> = vec![
        ("empty object", b"{}".to_vec(), LIST_UNREADABLE, None),
        (
            "array",
            b"[]".to_vec(),
            LIST_UNREADABLE,
            invalid_reply.clone(),
        ),
        (
            "not JSON",
            b"result".to_vec(),
            LIST_UNREADABLE,
            invalid_reply.clone(),
        ),
        (
            "error envelope",
            br#"{"error":{"code":"harness_move_list_gone","message":"x"}}"#.to_vec(),
            LIST_UNREADABLE,
            invalid_reply.clone(),
        ),
        (
            "page in a result envelope",
            serde_json::to_vec(&json!({"result": full})).unwrap(),
            LIST_UNREADABLE,
            invalid_reply.clone(),
        ),
        (
            "result null",
            br#"{"result":null}"#.to_vec(),
            LIST_UNREADABLE,
            invalid_reply,
        ),
        (
            "page with an extra member",
            serde_json::to_vec(&extra).unwrap(),
            LIST_UNREADABLE,
            None,
        ),
        (
            "empty page for a non-empty list",
            serde_json::to_vec(&empty).unwrap(),
            LIST_MISMATCH,
            None,
        ),
    ];
    for (name, body, code, detail) in cases {
        let refusal = block_on(read(&bodies(body), &chat(), &reference(list))).unwrap_err();
        assert_eq!(refusal.code, code, "{name}: {refusal:?}");
        assert_eq!(refusal.detail, detail, "{name}");
    }
    // The bare page itself is read.
    let page = serde_json::to_vec(&full).unwrap();
    assert_eq!(
        block_on(read(&bodies(page), &chat(), &reference(list))).unwrap(),
        list
    );
}

/// A page whose base64 text is longer than a page asked for can have is
/// refused before it is decoded: here it is not even valid base64, and the
/// refusal is the size cap's, not a decoding error.
#[test]
fn an_encoded_page_over_the_cap_is_refused_before_decoding() {
    let list = LIST.as_bytes();
    let page = json!({
        "list_id": "list-1", "offset": 0,
        "data_base64": "!".repeat(MAX_ENCODED_PAGE + 1),
        "next_offset": null,
    });
    let refusal = block_on(read(
        &bodies(serde_json::to_vec(&page).unwrap()),
        &chat(),
        &reference(list),
    ))
    .unwrap_err();
    assert_eq!(refusal.code, LIST_UNREADABLE, "{refusal:?}");
    assert!(refusal.message.contains("holds more than"), "{refusal:?}");
}
