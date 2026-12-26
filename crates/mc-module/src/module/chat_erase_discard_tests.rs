//! After an erase, Engram is asked to discard the chat's stream without
//! waiting for the retire's next round, and asked again when it refuses.

use super::tests::{erase_worker, module_with, moved_once, reviewed_chats_in, BOX_ID};
use super::*;
use crate::client::{Child, ClientError, DoorRefusal};
use cortexkit_role_compaction::{
    read::{Head, ReadPage, ReadRequest},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use std::sync::Mutex;

/// Engram's door: it refuses the first discard for now and does the others.
#[derive(Clone, Default)]
struct Door(Arc<Mutex<Vec<String>>>);

impl RunnerClient for Door {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(ReadPage::new(vec![], Head::new()))
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!("an erase applies no view")
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!("an erase asks for no view")
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("an erase sends nothing")
    }
    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("an erase runs no summarizer")
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!("an erase runs no summarizer")
    }
    async fn door_call(
        &self,
        method: &str,
        params: Value,
        _: Duration,
    ) -> Result<Value, DoorRefusal> {
        assert_eq!(method, "session.discard");
        let mut asked = self.0.lock().unwrap();
        asked.push(params["sessionRef"].as_str().unwrap().to_owned());
        if asked.len() == 1 {
            return Err(DoorRefusal {
                code: "lease_unavailable".into(),
                message: "the chat's runner still holds the session".into(),
                detail: None,
            });
        }
        Ok(json!({"floor": 1}))
    }
}

impl Router for Door {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        unreachable!("an erase selects no model")
    }
    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        unreachable!("an erase reports nothing")
    }
}

#[tokio::test(start_paused = true)]
async fn an_erase_asks_for_the_discard_at_once_and_again_after_a_refusal() {
    for (way, runner, harness, session) in [
        ("chat.erase", "broca", "broca", "worker-chat"),
        ("removal", "thalamus-harness", "opencode", "a-first"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let door = Door::default();
        let module = module_with(dir.path(), door.clone());
        let db = module.inner.db.clone().unwrap();
        let key = SessionRef::new(runner, harness, session);
        moved_once(module.journal(), &key, false);
        if way == "removal" {
            let removal = reviewed_chats_in(&db, None);
            crate::embedding::circuit_tests::without_auto_advance(
                "project removal",
                module.erase_reviewed_project_chats(&db, &removal, BOX_ID),
            )
            .await
            .unwrap();
        } else {
            let erased = erase_worker(&module, &key).await;
            assert_eq!(erased.unwrap(), json!({"erased": true}));
        }
        // The store's writer runs in real time, the waits between the tries
        // on the paused clock.
        let started = std::time::Instant::now();
        loop {
            let left = db.with_connection(|conn| rows::erased_streams(conn).unwrap());
            if left.is_empty() {
                break;
            }
            let hangs = started.elapsed() > Duration::from_secs(60);
            assert!(!hangs, "{way}: {left:?} still wait for their discard"); // timing-ok: ends a hang; the discard has no event to wait for
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let stream = retire::engram_ref(runner, harness, session);
        assert_eq!(*door.0.lock().unwrap(), [stream.clone(), stream], "{way}");
    }
}
