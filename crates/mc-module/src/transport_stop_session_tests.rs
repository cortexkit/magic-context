use super::*;
use crate::client::ChildCancel;
use crate::stop_session::{Kind, Sessions};
use crate::summary::account_wait::SendKind;
use crate::summary::run::{send_and_wait, Model};
use cortexkit_role_llm_runner::run::states;
use cortexkit_role_tool_provider::stop_session::{StopSessionArguments, StopSessionReply};
use std::sync::atomic::{AtomicUsize, Ordering};
use subc_client_rs::RouteHandle;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

macro_rules! sample {
    ($name:literal) => {
        include_bytes!(concat!("../testdata/mc-stop-session-v1/", $name))
    };
}

fn chat() -> SessionRef {
    SessionRef::new("runner", "app", "chat")
}

fn handler() -> Handler {
    Handler::new(Module::new(
        SubcRunnerClient::new(
            PathBuf::from("unused"),
            Arc::new(ChildScopes::new("ck-mc-test")),
        ),
        crate::pass::Settings::default(),
        None,
        None,
    ))
}

async fn bind(handler: &Handler, channel: u16, owner: &SessionRef, role: Option<(&str, &str)>) {
    let mut request = RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        RouteTarget::ToolProvider {
            module_id: "ck-mc-test".into(),
        },
        BindIdentity::new(&owner.harness, &owner.session),
    );
    request.principal = Some(Principal::Reserved {
        module_id: owner.runner.clone(),
    });
    request.role_versions = role
        .map(|(name, version)| std::collections::BTreeMap::from([(name.into(), version.into())]));
    handler.on_bind(&request).await;
    assert!(handler.bound.lock().unwrap().contains_key(&channel));
}

async fn stop(handler: &Handler, channel: u16, id: &str) -> StopSessionReply {
    let request = StopSessionArguments::new(id).into_request();
    let raw = handler
        .dispatch(channel, &serde_json::to_vec(&request).unwrap())
        .await
        .unwrap();
    let reply: StopSessionReply = serde_json::from_slice(&raw).unwrap();
    reply.validate().unwrap();
    reply
}

#[derive(Clone, Copy)]
enum ReplyMode {
    Cancel,
    Finished,
    NotActive,
    Refuse,
    Silent,
    SlowStatus,
    Queued,
    LostReplay,
    UnknownSend,
    Late,
    Preparing,
}

struct Runner {
    id: String,
    answer: ReplyMode,
    read: Notify,
    sent: Notify,
    send_release: Notify,
    result_release: Notify,
    sends: AtomicUsize,
    reads: AtomicUsize,
    cancels: Mutex<Vec<(SessionRef, String)>>,
    withdrawals: Mutex<Vec<String>>,
}

impl Runner {
    fn new(id: &str, answer: ReplyMode) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            answer,
            read: Notify::new(),
            sent: Notify::new(),
            send_release: Notify::new(),
            result_release: Notify::new(),
            sends: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            cancels: Mutex::default(),
            withdrawals: Mutex::default(),
        })
    }
}

impl RunnerClient for Runner {
    async fn child_temperature(&self, _: &Child) -> bool {
        if matches!(self.answer, ReplyMode::Preparing) {
            self.sent.notify_one();
            self.send_release.notified().await;
        }
        false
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
        let prior = self.sends.fetch_add(1, Ordering::SeqCst);
        self.sent.notify_one();
        match self.answer {
            ReplyMode::Late => self.send_release.notified().await,
            ReplyMode::UnknownSend => return Err(ClientError::unanswered("unknown send")),
            ReplyMode::LostReplay if prior > 0 => {
                return Err(ClientError::unanswered("lost replay"))
            }
            ReplyMode::Queued | ReplyMode::LostReplay => {
                let mut reply = SendReply::new("pending");
                reply.submission_id = Some("queued-1".into());
                return Ok(reply);
            }
            _ => {}
        }
        Ok(SendReply::new(states::ACTIVE).with_run_id(&self.id))
    }

    async fn retract_child_send(
        &self,
        _: &Child,
        id: &str,
    ) -> Result<crate::client::ChildRetract, ClientError> {
        self.withdrawals.lock().unwrap().push(id.into());
        Ok(crate::client::ChildRetract::Retracted)
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        let prior = self.reads.fetch_add(1, Ordering::SeqCst);
        self.read.notify_one();
        let completed = || {
            RunResult::new(&self.id, states::COMPLETED).with_final_message(
                cortexkit_role_llm_runner::run::FinalMessage {
                    ordinal: 1,
                    mid: "answer".into(),
                    text: String::new(),
                },
            )
        };
        if matches!(self.answer, ReplyMode::Late) {
            self.result_release.notified().await;
            return Ok(completed());
        }
        if prior > 0 && matches!(self.answer, ReplyMode::Finished | ReplyMode::NotActive) {
            return Ok(completed());
        }
        std::future::pending().await
    }

    async fn child_status(&self, _: &Child, _: RunStatusRequest) -> Result<RunStatus, ClientError> {
        if matches!(self.answer, ReplyMode::SlowStatus) {
            return std::future::pending().await;
        }
        Ok(RunStatus::new(
            if matches!(self.answer, ReplyMode::Finished) {
                states::COMPLETED
            } else {
                states::ACTIVE
            },
        ))
    }

    async fn cancel_child_run_outcome(
        &self,
        child: &Child,
        id: &str,
    ) -> Result<ChildCancel, ClientError> {
        self.cancels
            .lock()
            .unwrap()
            .push((child.session.clone(), id.into()));
        match self.answer {
            ReplyMode::Cancel | ReplyMode::SlowStatus | ReplyMode::Late => {
                Ok(ChildCancel::Accepted)
            }
            ReplyMode::Finished => panic!("a finished run must not receive a cancel"),
            ReplyMode::NotActive => Ok(ChildCancel::NotActive),
            ReplyMode::Refuse => Err(ClientError::refused(
                "runner_refused",
                "private runner diagnostic",
            )),
            ReplyMode::Silent => std::future::pending().await,
            ReplyMode::Queued
            | ReplyMode::LostReplay
            | ReplyMode::UnknownSend
            | ReplyMode::Preparing => panic!("the send did not name a run"),
        }
    }
}

async fn start(
    sessions: &Arc<Sessions>,
    owner: SessionRef,
    kind: Option<Kind>,
    send: SendKind,
    runner: Arc<Runner>,
) -> JoinHandle<()> {
    let task = launch(sessions, owner, kind, send, runner.clone());
    runner.read.notified().await;
    task
}

fn launch(
    sessions: &Arc<Sessions>,
    owner: SessionRef,
    kind: Option<Kind>,
    send: SendKind,
    runner: Arc<Runner>,
) -> JoinHandle<()> {
    let sessions = sessions.clone();
    tokio::spawn(async move {
        let model =
            cortexkit_role_compaction::setup::ModelRef::new("private-provider", "private-model");
        let child = Child {
            session: SessionRef::new(&owner.runner, "child-harness", &runner.id),
            payer: crate::client::Payer::Unnamed,
            project_root: None,
        };
        let how = Model {
            model: &model,
            decision_id: "selection",
            output_tokens: 32,
            system: "secret system prompt",
            deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            continuation: false,
            creates_child: true,
            keep_child: false,
            cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
            plan: None,
            send,
            attribution: None,
        };
        let mut usage = None;
        let work = send_and_wait(
            runner.as_ref(),
            &child,
            "send",
            "private chat text",
            &how,
            &mut usage,
        );
        let result = if let Some(kind) = kind {
            let stage = matches!(kind, Kind::MemoryStep).then(|| (runner.id.clone(), vec![]));
            sessions.track(&owner, kind, stage, work).await
        } else {
            work.await
        };
        use crate::summary::run::SummaryError;
        match runner.answer {
            ReplyMode::Finished | ReplyMode::NotActive | ReplyMode::Late => assert!(
                result.is_ok(),
                "a completed run keeps its normal reader result"
            ),
            ReplyMode::Queued | ReplyMode::LostReplay => {
                assert!(
                    matches!(result, Err(SummaryError::SessionStopped(error)) if matches!(*error, SummaryError::NeverRan(_)))
                )
            }
            ReplyMode::UnknownSend => assert!(
                matches!(result, Err(SummaryError::SessionStopped(error)) if matches!(*error, SummaryError::Uncertain(_)))
            ),
            ReplyMode::Preparing => assert!(matches!(result, Err(SummaryError::StoppedBeforeSend))),
            _ => {}
        }
    })
}

const KINDS: [(Kind, SendKind, &str, &str); 3] = [
    (
        Kind::Summary,
        SendKind::TurnOne,
        "summary",
        "Summary of older messages",
    ),
    (
        Kind::MemoryStep,
        SendKind::TurnTwo,
        "memory_step",
        "Memory step",
    ),
    (
        Kind::SuperSummary,
        SendKind::TurnTwo,
        "super_summary",
        "Summary of summaries",
    ),
];

#[tokio::test(start_paused = true)]
async fn stop_session_each_kind_reports_ack_finished_refusal_and_unanswered() {
    for (mode, outcome, reason, elapsed, expected) in [
        (
            ReplyMode::Cancel,
            "stopped",
            None,
            Duration::ZERO,
            sample!("reply-stopped.json").as_slice(),
        ),
        (
            ReplyMode::Finished,
            "already_finished",
            None,
            Duration::ZERO,
            sample!("reply-finished.json").as_slice(),
        ),
        (
            ReplyMode::NotActive,
            "already_finished",
            None,
            Duration::ZERO,
            sample!("reply-finished.json").as_slice(),
        ),
        (
            ReplyMode::SlowStatus,
            "stopped",
            None,
            Duration::from_secs(1),
            sample!("reply-stopped.json").as_slice(),
        ),
        (
            ReplyMode::Refuse,
            "could_not_stop",
            Some("Cancel was refused"),
            Duration::ZERO,
            sample!("reply-refused.json").as_slice(),
        ),
        (
            ReplyMode::Silent,
            "could_not_stop",
            Some("Cancel was not confirmed"),
            Duration::from_secs(5),
            sample!("reply-unconfirmed.json").as_slice(),
        ),
    ] {
        let handler = handler();
        bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
        let mut live = Vec::new();
        for (kind, send, tag, label) in KINDS {
            let runner = Runner::new(tag, mode);
            let task = start(
                handler.module.stop_sessions(),
                chat(),
                Some(kind),
                send,
                runner.clone(),
            )
            .await;
            live.push((runner, task, tag, label));
        }
        let began = tokio::time::Instant::now();
        let reply = stop(&handler, 1, "stop-1").await;
        assert_eq!(
            began.elapsed(),
            elapsed,
            "the three cancels share one budget"
        );
        assert_eq!(reply.items.len(), KINDS.len());
        assert_eq!(reply.more, None);
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            serde_json::from_slice::<Value>(expected).unwrap()
        );
        for (item, (runner, task, kind, label)) in reply.items.iter().zip(live) {
            assert_eq!(item.kind, kind);
            assert_eq!(item.label, label);
            assert_eq!(item.id.as_deref(), Some(kind));
            assert_eq!(item.outcome, outcome);
            assert_eq!(item.reason.as_deref(), reason);
            task.await.unwrap();
            let cancels = runner.cancels.lock().unwrap();
            if matches!(mode, ReplyMode::Finished) {
                assert!(cancels.is_empty());
            } else {
                assert_eq!(
                    *cancels,
                    [(
                        SessionRef::new("runner", "child-harness", kind),
                        kind.into()
                    )]
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_repeats_keep_first_reply_and_do_not_stop_later_runs() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    bind(&handler, 2, &chat(), Some(TOOL_ROLE)).await;
    let runner = Runner::new("first", ReplyMode::Silent);
    let first_run = start(
        handler.module.stop_sessions(),
        chat(),
        Some(Kind::Summary),
        SendKind::TurnOne,
        runner.clone(),
    )
    .await;
    let (a, b) = tokio::join!(stop(&handler, 1, "same"), stop(&handler, 2, "same"));
    assert_eq!(a, b);
    first_run.await.unwrap();
    assert_eq!(runner.cancels.lock().unwrap().len(), 1);

    let later = Runner::new("later", ReplyMode::Cancel);
    let later_run = start(
        handler.module.stop_sessions(),
        chat(),
        Some(Kind::Summary),
        SendKind::TurnOne,
        later.clone(),
    )
    .await;
    assert_eq!(stop(&handler, 2, "same").await, a);
    assert!(later.cancels.lock().unwrap().is_empty());
    let b = stop(&handler, 1, "new").await;
    assert_eq!(b.items[0].id.as_deref(), Some("later"));
    later_run.await.unwrap();
    assert_eq!(later.cancels.lock().unwrap().len(), 1);

    for i in 0..8 {
        assert!(stop(&handler, 1, &format!("recent-{i}"))
            .await
            .items
            .is_empty());
    }
    let evicted = Runner::new("after-eviction", ReplyMode::Cancel);
    let run = start(
        handler.module.stop_sessions(),
        chat(),
        Some(Kind::Summary),
        SendKind::TurnOne,
        evicted.clone(),
    )
    .await;
    assert_eq!(
        stop(&handler, 1, "same").await,
        a,
        "the ninth ID does not evict the first"
    );
    assert!(evicted.cancels.lock().unwrap().is_empty());
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    tokio::time::advance(Duration::from_secs(600)).await;
    let run = start(
        handler.module.stop_sessions(),
        chat(),
        Some(Kind::Summary),
        SendKind::TurnOne,
        evicted.clone(),
    )
    .await;
    assert_eq!(
        stop(&handler, 1, "same").await.items[0].id.as_deref(),
        Some("after-eviction")
    );
    run.await.unwrap();
    assert_eq!(evicted.cancels.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn stop_session_route_key_includes_principal_harness_and_session() {
    let handler = handler();
    let owner = chat();
    bind(&handler, 1, &owner, Some(TOOL_ROLE)).await;
    let worker = Runner::new("elsewhere", ReplyMode::Cancel);
    let task = start(
        handler.module.stop_sessions(),
        owner.clone(),
        Some(Kind::Summary),
        SendKind::TurnOne,
        worker.clone(),
    )
    .await;
    for (channel, other) in [
        (
            2,
            SessionRef::new("another-runner", &owner.harness, &owner.session),
        ),
        (
            3,
            SessionRef::new(&owner.runner, "another-harness", &owner.session),
        ),
        (
            4,
            SessionRef::new(&owner.runner, &owner.harness, "another-chat"),
        ),
    ] {
        bind(&handler, channel, &other, Some(TOOL_ROLE)).await;
        assert!(stop(&handler, channel, "same-id").await.items.is_empty());
        assert!(worker.cancels.lock().unwrap().is_empty());
    }
    assert_eq!(stop(&handler, 1, "same-id").await.items.len(), 1);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stop_session_nightly_model_run_is_not_chat_work() {
    untracked_model_is_not_stopped(SendKind::Dream).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_lab_model_run_is_not_chat_work() {
    untracked_model_is_not_stopped(SendKind::Bench).await;
}

async fn untracked_model_is_not_stopped(send: SendKind) {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let worker = Runner::new("not-chat-work", ReplyMode::Cancel);
    let task = start(
        handler.module.stop_sessions(),
        chat(),
        None,
        send,
        worker.clone(),
    )
    .await;
    assert!(stop(&handler, 1, "stop-1").await.items.is_empty());
    assert!(!task.is_finished());
    assert!(worker.cancels.lock().unwrap().is_empty());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn stop_session_empty_and_wrong_route_refusals() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    bind(
        &handler,
        2,
        &SessionRef::new("runner", MODULE_LEVEL_HARNESS, "catalog"),
        Some(TOOL_ROLE),
    )
    .await;
    bind(&handler, 3, &chat(), None).await;
    bind(&handler, 4, &chat(), Some(COMPACTION_ROLE)).await;
    bind(&handler, 5, &chat(), Some(HOOK_ROLE)).await;
    bind(
        &handler,
        6,
        &SessionRef::new("runner", "app", ""),
        Some(TOOL_ROLE),
    )
    .await;
    let request = sample!("request.json");
    let decoded: ToolCallRequest = serde_json::from_slice(request).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::to_value(StopSessionArguments::new("stop-1").into_request()).unwrap()
    );
    let reply: StopSessionReply =
        serde_json::from_slice(&handler.dispatch(1, request).await.unwrap()).unwrap();
    reply.validate().unwrap();
    assert!(reply.items.is_empty());
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        serde_json::from_slice::<Value>(sample!("reply-empty.json")).unwrap()
    );
    for channel in [2, 3, 6, 9] {
        let error = handler.dispatch(channel, request).await.unwrap_err();
        assert_eq!(
            cortexkit_role_tool_provider::errors::invalid_request_field(&error_body(error)),
            Some("route")
        );
    }
    for channel in [4, 5] {
        assert!(handler.dispatch(channel, request).await.is_err());
    }
}

fn error_body(error: Refusal) -> subc_protocol::ErrorBody {
    let mut body = subc_protocol::ErrorBody::new(error.code, error.message);
    body.detail = error.detail;
    body
}

#[tokio::test]
async fn stop_session_bound_route_answers_before_the_move_gate() {
    use crate::agent_data::journal::{Moving, MovingState, Released};
    use cortexkit_role_agent_data::release::ArchiveId;

    let handler = handler();
    let owner = chat();
    bind(&handler, 1, &owner, Some(TOOL_ROLE)).await;
    let journal = handler.module.journal();
    for (archived, gate) in [(false, "session_moving"), (true, "session_moved")] {
        journal
            .change(|contents| {
                let entry = contents.session_mut(&owner.runner, &owner.harness, &owner.session);
                let cut = "0123456789abcdef0123456789abcdef";
                entry.moving = (!archived).then(|| Moving {
                    cut: cut.into(),
                    state: MovingState::Frozen,
                });
                entry.released = archived.then(|| Released {
                    cut: cut.into(),
                    holder: String::new(),
                    holder_box: None,
                    archive: Some(ArchiveId::new(cut).unwrap()),
                });
            })
            .unwrap();
        assert_eq!(journal.gate().check(&owner).unwrap_err().code, gate);
        let reply = stop(&handler, 1, gate).await;
        assert!(reply.items.is_empty() && reply.more.is_none(), "{gate}");
        assert_eq!(journal.gate().check(&owner).unwrap_err().code, gate);
    }
}

#[tokio::test]
async fn stop_session_pinned_contract_vectors_reach_the_real_handler() {
    use cortexkit_role_tool_provider::{
        errors,
        stop_session::{check_request, SessionKey},
        vectors,
    };

    let vectors: Value = serde_json::from_str(vectors::STOP_SESSION_JSON).unwrap();
    let reply: StopSessionReply = serde_json::from_value(vectors["reply"].clone()).unwrap();
    reply.validate().unwrap();
    assert_eq!(serde_json::to_value(reply).unwrap(), vectors["reply"]);
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let key = SessionKey::new("runner", "app", "chat");
    for case in vectors["requests"].as_array().unwrap() {
        let bound = case["bound"].as_bool().unwrap();
        let bytes = serde_json::to_vec(&case["request"]).unwrap();
        let request: ToolCallRequest = serde_json::from_slice(&bytes).unwrap();
        let expected = check_request(&request, bound.then_some(&key));
        let got = handler.dispatch(if bound { 1 } else { 2 }, &bytes).await;
        assert_eq!(got.is_ok(), case["valid"].as_bool().unwrap(), "{case}");
        match (expected, got) {
            (Ok(_), Ok(body)) => serde_json::from_slice::<StopSessionReply>(&body)
                .unwrap()
                .validate()
                .unwrap(),
            (Err(expected), Err(got)) => {
                let got = error_body(got);
                assert_eq!(got.code, "invalid_request");
                assert_eq!(errors::invalid_request_field(&got), case["field"].as_str());
                assert_eq!(
                    serde_json::to_value(got).unwrap(),
                    serde_json::to_value(expected).unwrap()
                );
            }
            _ => panic!("the handler disagrees with the pinned validator: {case}"),
        }
    }
}

#[tokio::test]
async fn stop_session_manifest_and_role_describe_declare_the_provider_capability() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let body = serde_json::to_vec(&ToolCallRequest::new(
        cortexkit_role_tool_provider::ops::ROLE_DESCRIBE,
        json!({}),
    ))
    .unwrap();
    let reply: Value = serde_json::from_slice(&handler.dispatch(1, &body).await.unwrap()).unwrap();
    assert_eq!(
        reply["majors"][0]["ops"],
        json!(["role.describe", "tool.catalog", "tool.stop_session"])
    );
    assert_eq!(
        reply["capabilities"],
        json!([
            "compacting-preflight/v1",
            cortexkit_role_compaction::COMPACTION_MEDIA_LIMITS_PROVIDES,
            subc_protocol::scope::BIND_NO_PROJECT_CAPABILITY,
            subc_protocol::scope::SCOPE_WORKDIR_CAPABILITY,
            "stop-session/v1",
            "tool-catalog-tools/v1",
            "tool-catalog-tools-omit/v1",
            "tool-catalog-direct/v1",
        ])
    );
    for enabled in [false, true] {
        use cortexkit_role_compaction as cp;
        use subc_protocol::{peer, scope};

        let mut expected = vec![
            peer::OBSERVED_PEER_CAPABILITY,
            peer::OPERATOR_APP_CAPABILITY,
            "memory-pack/v1",
            crate::memory_profile::consumer::CAPABILITY,
            "ck-catalog-consumer-check-replaces/v1",
            "cap-memory-changelog/v1",
            cp::COMPACTION_PROVIDES,
            cp::COMPACTION_OMITTED_PARTS_PROVIDES,
            cp::COMPACTION_ENTRY_SPEAKS_FOR_PROVIDES,
            cp::COMPACTION_HOST_PARTS_PROVIDES,
            cp::COMPACTION_HOST_FRAME_PROVIDES,
            cp::COMPACTION_HOST_FRAMES_PROVIDES,
            cp::COMPACTION_SIGNED_FLOOR_PROVIDES,
            cp::COMPACTION_SEALED_HISTORY_PROVIDES,
            cp::COMPACTION_HOST_COMPACTED_PROVIDES,
            cp::COMPACTION_FORKS_PROVIDES,
            cp::COMPACTION_NOTES_TOKENS_PROVIDES,
            cp::COMPACTION_LIMITS_PROVIDES,
            cp::COMPACTION_MEDIA_LIMITS_PROVIDES,
            cp::COMPACTION_RENDER_FAILED_PROVIDES,
            cp::COMPACTION_NUMBERS_UNKNOWN_PROVIDES,
            cp::COMPACTION_STATEMENT_SEQ_PROVIDES,
            "mc-app-read/v1",
            "mc-context-read/v1",
            "magic-context-chat-erase-workers/v1",
            "import-old-projects/v1",
            "doctor/v1",
            cortexkit_role_user_commands::PROVIDES,
            cortexkit_role_tool_provider::PROVIDES,
            "call-modes/v1",
            step::PROVIDES,
            scope::BIND_NO_PROJECT_CAPABILITY,
            scope::SCOPE_WORKDIR_CAPABILITY,
            "scope-personal/v1",
            scope::FLOW_SCOPES_CAPABILITY,
            scope::SCOPE_ON_BEHALF_OF_CAPABILITY,
            scope::SCOPE_BILLED_TO_PARENT_CAPABILITY,
        ];
        expected.push("stop-session/v1");
        if enabled {
            expected.push(cortexkit_role_agent_data::PROVIDES);
        }
        let manifest = serde_json::to_value(manifest_for("magic-context", enabled)).unwrap();
        let mut actual = manifest["capabilities"]["provides"]
            .as_array()
            .unwrap()
            .iter()
            .map(|claim| claim.as_str().unwrap())
            .collect::<Vec<_>>();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_marks_a_stage_between_runs_without_inventing_a_run_id() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let (active, started) = tokio::sync::oneshot::channel();
    let (resume, next_check) = tokio::sync::oneshot::channel();
    let stage = tokio::spawn({
        let sessions = handler.module.stop_sessions().clone();
        async move {
            sessions
                .track(
                    &chat(),
                    Kind::MemoryStep,
                    Some(("between".into(), vec![1])),
                    async {
                        active.send(()).unwrap();
                        next_check.await.unwrap();
                        assert!(crate::stop_session::stopping());
                        assert!(
                            crate::stop_session::Reading::start().is_err(),
                            "the next check must not start"
                        );
                    },
                )
                .await;
        }
    });
    started.await.unwrap();
    let reply = stop(&handler, 1, "stop-between");
    tokio::pin!(reply);
    std::future::poll_fn(|cx| {
        use std::{future::Future, task::Poll};
        assert!(reply.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(stop(&handler, 1, "another-id-while-resting")
        .await
        .items
        .is_empty());
    resume.send(()).unwrap();
    assert_eq!(
        serde_json::to_value(reply.await).unwrap(),
        serde_json::from_slice::<Value>(sample!("reply-between-runs.json")).unwrap()
    );
    stage.await.unwrap();
    assert!(stop(&handler, 1, "new-id").await.items.is_empty());
}

#[tokio::test(start_paused = true)]
async fn stop_session_omits_display_items_but_stops_every_selected_stage() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let (active, mut started) = tokio::sync::mpsc::unbounded_channel();
    let resume = Arc::new(tokio::sync::Semaphore::new(0));
    let mut tasks = Vec::new();
    for i in 0..65 {
        let (sessions, active, resume) = (
            handler.module.stop_sessions().clone(),
            active.clone(),
            resume.clone(),
        );
        tasks.push(tokio::spawn(async move {
            sessions
                .track(
                    &chat(),
                    Kind::MemoryStep,
                    Some((format!("stage-{i}"), vec![])),
                    async {
                        active.send(()).unwrap();
                        resume.acquire().await.unwrap().forget();
                        assert!(crate::stop_session::stopping());
                    },
                )
                .await;
        }));
    }
    for _ in 0..65 {
        started.recv().await.unwrap();
    }
    let answer = stop(&handler, 1, "stop-many");
    tokio::pin!(answer);
    std::future::poll_fn(|cx| {
        use std::{future::Future, task::Poll};
        assert!(answer.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    resume.add_permits(65);
    assert_eq!(
        serde_json::to_value(answer.await).unwrap(),
        serde_json::from_slice::<Value>(sample!("reply-omitted.json")).unwrap()
    );
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_does_not_cancel_a_send_whose_run_id_arrives_after_the_budget() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let runner = Runner::new("late-ID", ReplyMode::Late);
    let run = launch(
        handler.module.stop_sessions(),
        chat(),
        Some(Kind::Summary),
        SendKind::TurnOne,
        runner.clone(),
    );
    runner.sent.notified().await;
    let start = tokio::time::Instant::now();
    let reply = stop(&handler, 1, "stop-pending").await;
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert_eq!(
        serde_json::to_value(&reply).unwrap(),
        serde_json::from_slice::<Value>(sample!("reply-pending.json")).unwrap()
    );
    runner.send_release.notify_one();
    runner.read.notified().await;
    // Entering the result read proves that the late run ID was recorded. A
    // stop whose time has passed cannot cancel that run, so the test can
    // assert at once, without first yielding to let other tasks run.
    assert!(runner.cancels.lock().unwrap().is_empty());
    runner.result_release.notify_one();
    run.await.unwrap();
    assert!(runner.cancels.lock().unwrap().is_empty());
    assert_eq!(stop(&handler, 1, "stop-pending").await, reply);
}

#[tokio::test(start_paused = true)]
async fn stop_session_withdraws_queued_work_and_ends_resend_waits() {
    for (mode, expected_sends, confirmed) in [
        (ReplyMode::Queued, 1, true),
        (ReplyMode::LostReplay, 2, true),
        (ReplyMode::UnknownSend, 1, false),
    ] {
        let handler = handler();
        bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
        let runner = Runner::new("never-named", mode);
        let run = launch(
            handler.module.stop_sessions(),
            chat(),
            Some(Kind::Summary),
            SendKind::TurnOne,
            runner.clone(),
        );
        while runner.sends.load(Ordering::SeqCst) < expected_sends {
            runner.sent.notified().await;
        }
        let requested = tokio::time::Instant::now();
        let reply = stop(&handler, 1, "stop-queued").await;
        assert_eq!(
            requested.elapsed(),
            Duration::ZERO,
            "do not wait for another resend"
        );
        let expected = if confirmed {
            sample!("reply-summary-without-id.json").as_slice()
        } else {
            sample!("reply-pending.json").as_slice()
        };
        assert_eq!(
            serde_json::to_value(reply).unwrap(),
            serde_json::from_slice::<Value>(expected).unwrap()
        );
        run.await.unwrap();
        let withdrawals = runner.withdrawals.lock().unwrap();
        if confirmed {
            assert_eq!(*withdrawals, ["queued-1"]);
        } else {
            assert!(withdrawals.is_empty());
        }
        assert_eq!(runner.sends.load(Ordering::SeqCst), expected_sends);
        assert!(runner.cancels.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_lists_tracked_summary_before_its_first_send() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let runner = Runner::new("not-yet-sent", ReplyMode::Preparing);
    let run = launch(
        handler.module.stop_sessions(),
        chat(),
        Some(Kind::Summary),
        SendKind::TurnOne,
        runner.clone(),
    );
    runner.sent.notified().await;
    let reply = stop(&handler, 1, "stop-preparation").await;
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        serde_json::from_slice::<Value>(sample!("reply-summary-without-id.json")).unwrap()
    );
    runner.send_release.notify_one();
    run.await.unwrap();
    assert_eq!(runner.sends.load(Ordering::SeqCst), 0);
    assert!(runner.cancels.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stop_session_warns_once_per_unconfirmed_run_and_keeps_diagnostics_private() {
    let capture = crate::test_log::capture();
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    let mut tasks = Vec::new();
    for (id, mode) in [
        ("refused-id", ReplyMode::Refuse),
        ("silent-id", ReplyMode::Silent),
        ("ok-id", ReplyMode::Cancel),
    ] {
        tasks.push(
            start(
                handler.module.stop_sessions(),
                chat(),
                Some(Kind::Summary),
                SendKind::TurnOne,
                Runner::new(id, mode),
            )
            .await,
        );
    }
    let first = stop(&handler, 1, "stop-logging").await;
    assert_eq!(stop(&handler, 1, "stop-logging").await, first);
    for task in tasks {
        task.await.unwrap();
    }
    let log = capture.text();
    let warnings: Vec<_> = log
        .lines()
        .filter(|line| line.contains("session stop could not confirm cancellation"))
        .collect();
    assert_eq!(warnings.len(), 2, "{log}");
    for (warning, id) in warnings.iter().zip(["refused-id", "silent-id"]) {
        assert!(
            warning.contains("WARN")
                && warning.contains("stop-logging")
                && warning.contains(id)
                && warning.contains("could_not_stop"),
            "{warning}"
        );
    }
    assert!(!log.contains("private runner diagnostic"));
    assert!(!log.contains("private chat text"));
}

#[tokio::test]
async fn stop_session_refusal_samples_match_real_handler() {
    let handler = handler();
    bind(&handler, 1, &chat(), Some(TOOL_ROLE)).await;
    bind(
        &handler,
        2,
        &SessionRef::new("runner", MODULE_LEVEL_HARNESS, "catalog"),
        Some(TOOL_ROLE),
    )
    .await;
    type RefusalCase = (
        u16,
        &'static [u8],
        &'static str,
        &'static str,
        &'static [u8],
    );
    let cases: [RefusalCase; 5] = [
        (
            2,
            sample!("request.json"),
            "route",
            "refusal-route.json",
            sample!("refusal-route.json"),
        ),
        (
            1,
            sample!("request-unknown-argument.json"),
            "arguments.session",
            "refusal-unknown-argument.json",
            sample!("refusal-unknown-argument.json"),
        ),
        (
            1,
            sample!("request-call-key.json"),
            "call_key",
            "refusal-call-key.json",
            sample!("refusal-call-key.json"),
        ),
        (
            1,
            sample!("request-invalid-request-id.json"),
            "arguments.request_id",
            "refusal-request-id.json",
            sample!("refusal-request-id.json"),
        ),
        (
            1,
            sample!("request-non-object.json"),
            "arguments",
            "refusal-arguments.json",
            sample!("refusal-arguments.json"),
        ),
    ];
    let mut replies = Vec::new();
    for (channel, request, field, name, reference) in cases {
        let error = error_body(handler.dispatch(channel, request).await.unwrap_err());
        assert_eq!(error.code, "invalid_request");
        assert_eq!(
            cortexkit_role_tool_provider::errors::invalid_request_field(&error),
            Some(field)
        );
        let value = serde_json::to_value(error).unwrap();
        if let Some(out) = std::env::var_os("MC_STOP_SAMPLES_OUT") {
            std::fs::write(PathBuf::from(out).join(name), format!("{value}\n")).unwrap();
        }
        replies.push((name, value, reference));
    }
    for (name, value, reference) in replies {
        assert_eq!(
            value,
            serde_json::from_slice::<Value>(reference).unwrap(),
            "{name}"
        );
    }
}

#[test]
fn stop_session_sample_bodies_match_sha256sums() {
    use sha2::{Digest, Sha256};

    let pins: &[(&str, &[u8])] = &[
        ("README.md", sample!("README.md")),
        ("refusal-arguments.json", sample!("refusal-arguments.json")),
        ("refusal-call-key.json", sample!("refusal-call-key.json")),
        (
            "refusal-request-id.json",
            sample!("refusal-request-id.json"),
        ),
        ("refusal-route.json", sample!("refusal-route.json")),
        (
            "refusal-unknown-argument.json",
            sample!("refusal-unknown-argument.json"),
        ),
        (
            "reply-between-runs.json",
            sample!("reply-between-runs.json"),
        ),
        ("reply-empty.json", sample!("reply-empty.json")),
        ("reply-finished.json", sample!("reply-finished.json")),
        ("reply-omitted.json", sample!("reply-omitted.json")),
        ("reply-pending.json", sample!("reply-pending.json")),
        ("reply-refused.json", sample!("reply-refused.json")),
        ("reply-stopped.json", sample!("reply-stopped.json")),
        (
            "reply-summary-without-id.json",
            sample!("reply-summary-without-id.json"),
        ),
        ("reply-unconfirmed.json", sample!("reply-unconfirmed.json")),
        ("request-call-key.json", sample!("request-call-key.json")),
        (
            "request-invalid-request-id.json",
            sample!("request-invalid-request-id.json"),
        ),
        (
            "request-non-object.json",
            sample!("request-non-object.json"),
        ),
        (
            "request-unknown-argument.json",
            sample!("request-unknown-argument.json"),
        ),
        ("request.json", sample!("request.json")),
    ];
    let expected: String = pins
        .iter()
        .map(|(name, bytes)| format!("{:x}  {name}\n", Sha256::digest(bytes)))
        .collect();
    assert_eq!(sample!("SHA256SUMS"), expected.as_bytes());
}
