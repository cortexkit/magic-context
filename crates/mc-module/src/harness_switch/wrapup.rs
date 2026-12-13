//! The wrap-up part of `mc-harness-switch/v1`, which prefrontal (the
//! Agent Coordination module, which runs a harness switch) calls before it
//! moves the chat: `wrapup.start` (summarize everything up to the chat's
//! newest message, as the person's "Summarize history" with keep 0) and the
//! `summarizer` reads and watch that prefrontal follows it with.

use super::*;
use crate::session::wrapup_switch::{SwitchWrapup, SwitchWrapupAnswer, SwitchWrapupRefusal};

/// The codes `wrapup.start` refuses with.
pub const SUMMARIZER_OFF: &str = "summarizer_off";
pub const NO_SAFE_BOUNDARY: &str = "no_safe_boundary";
pub const NOT_READY: &str = "not_ready";
/// `summarizer_off`'s cause when the chat's runner refused this module as
/// its summarizer (`compaction_not_permitted`), as opposed to a chat that
/// never had one.
pub const RUNNER_REFUSED: &str = "runner_refused";

/// The params of `wrapup.start`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WrapupParams {
    pub switch_id: String,
    pub chat: Chat,
}

/// The params of `summarizer.read`, `summarizer.watch` and
/// `summarizer.unwatch`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChatParams {
    pub chat: Chat,
}

fn validate_chat(chat: &Chat) -> Result<(), Refusal> {
    for (field, value) in [
        ("chat.harness", &chat.harness),
        ("chat.session", &chat.session),
        ("chat.runner", &chat.runner),
    ] {
        if value.is_empty() {
            return Err(Refusal::invalid_params(field, format!("{field} is empty")));
        }
    }
    Ok(())
}

impl WrapupParams {
    pub(super) fn validate(&self) -> Result<(), Refusal> {
        if self.switch_id.is_empty() {
            return Err(Refusal::invalid_params("switch_id", "switch_id is empty"));
        }
        if self.switch_id.len() > 200 {
            return Err(Refusal::invalid_params(
                "switch_id",
                "switch_id is longer than 200 bytes",
            ));
        }
        validate_chat(&self.chat)
    }
}

impl ChatParams {
    pub(super) fn validate(&self) -> Result<(), Refusal> {
        validate_chat(&self.chat)
    }
}

fn not_ready(message: &str, retry: bool, cause: Option<&str>) -> Refusal {
    let mut detail = json!({ "retry": retry });
    if let Some(cause) = cause {
        detail["cause"] = cause.into();
    }
    Refusal::new(NOT_READY, message, Some(detail))
}

/// Every reason the code gives for not starting a wrap-up, mapped to the
/// refusal the service sends: one table, so a new reason fails to build
/// until it is mapped.
/// `not_ready` with `retry: true` only for states that end by themselves;
/// `retry: false` (with a cause) for one that only the chat's own next turn
/// ends.
pub(crate) fn wrapup_refusal(why: SwitchWrapupRefusal) -> Refusal {
    use SwitchWrapupRefusal as Why;
    let soon =
        "The chat's history is being brought up to date; send the same request again shortly.";
    match why {
        Why::NotCompacting => Refusal::new(
            SUMMARIZER_OFF,
            "Magic Context does not summarize this chat: it never set it up as its summarizer.",
            None,
        ),
        Why::Suspended => Refusal::new(
            SUMMARIZER_OFF,
            "The chat's runner does not let Magic Context summarize this chat.",
            Some(json!({"cause": RUNNER_REFUSED})),
        ),
        Why::SummarizerDisabled => Refusal::new(
            SUMMARIZER_OFF,
            "This chat's preset has no summarizer.",
            None,
        ),
        Why::NoSafeBoundary => Refusal::new(
            NO_SAFE_BOUNDARY,
            "The chat's history cannot be cut at its newest message.",
            None,
        ),
        Why::IndexNotReady
        | Why::ViewUnknown
        | Why::ViewPending
        | Why::ShortOfMoveFloor
        | Why::ShortOfNumbersFloor
        | Why::SaveFailed => not_ready(soon, true, None),
        Why::TranscriptBehind => not_ready(
            "This chat has to run once before its history can be summarized.",
            false,
            Some("transcript_behind"),
        ),
        Why::MissingProjectFolder => not_ready(
            "This chat needs one turn before its history can be summarized.",
            false,
            Some("missing_project_folder"),
        ),
    }
}

/// A worker's answer to `wrapup.start` as the service answers it.
pub(crate) fn wrapup_answer(answer: SwitchWrapupAnswer) -> Result<Value, Refusal> {
    match answer {
        SwitchWrapupAnswer::Done(SwitchWrapup::Scheduled { total_messages, .. }) => {
            Ok(json!({"outcome": "scheduled", "total_messages": total_messages}))
        }
        SwitchWrapupAnswer::Done(SwitchWrapup::NothingToDo { through_message_id }) => Ok(
            json!({"outcome": "nothing_to_do", "through_message_id": through_message_id}),
        ),
        SwitchWrapupAnswer::Refused(why, reason) => {
            let mut refusal = wrapup_refusal(why);
            // The runner's own word for why it refused this module as the
            // chat's summarizer, so the caller can tell its cases apart.
            if let (Some(reason), Some(detail)) = (reason, refusal.detail.as_mut()) {
                if why == SwitchWrapupRefusal::Suspended {
                    detail["reason"] = reason.into();
                }
            }
            Err(refusal)
        }
        SwitchWrapupAnswer::Unknown => Err(Refusal::new(
            SESSION_UNKNOWN,
            "This module holds no saved state of this chat.",
            None,
        )),
        SwitchWrapupAnswer::Gated(refusal) => Err(refusal),
        SwitchWrapupAnswer::SummariesUnread => Err(not_ready(
            "The chat's summaries could not be read right now; send the same request again shortly.",
            true,
            None,
        )),
    }
}

/// `wrapup.start`. It takes no hold of its own. A chat another operation of
/// this module holds (a harness switch's check or move, or an agent-data
/// move in flight) is refused `chat_held`, exactly where `move.check` would
/// refuse it; a chat whose own move is recorded gets the gate's word
/// (`session_moving`, `session_moved`).
///
/// Once accepted, the request is recorded as work in flight under
/// `(switch_id, wrapup.start)` exactly as a move operation's is
/// ([`Switch::start`]), from that moment until the chat's worker answers:
/// the identical request attaches to it and gets the same answer, and a
/// different one is refused `request_conflict`. The worker's answer is
/// awaited on a task of its own, so a call that stops waiting after
/// [`WAIT`] leaves the work running for the next call to find.
pub(super) async fn serve_wrapup<C>(
    module: &Module<C>,
    params: WrapupParams,
) -> Result<Value, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    let digest: [u8; 32] =
        Sha256::digest(serde_json::to_vec(&(WRAPUP_START, &params)).expect("requests serialize"))
            .into();
    let switch = module.harness_switch();
    // Step 2 before memory: a remembered answer, or work in flight to
    // attach to, counts only once the questions a first call asks pass now.
    super::first_call_questions(module, super::Asking::Wrapup { chat: &params.chat }).await?;
    let outcome = match switch.begin(Op::Wrapup, &params.switch_id, digest)? {
        Begin::Answer(answer) => return Ok(answer),
        Begin::Attach(outcome) => outcome,
        Begin::Start => {
            let key = params.chat.session_ref();
            match switch.start(Op::Wrapup, &params.switch_id, "", digest)? {
                (Some((id, sender)), Begin::Attach(outcome)) => {
                    let module = module.clone();
                    let work = (params.switch_id.clone(), Op::Wrapup);
                    tokio::spawn(async move {
                        module.retract_idle_sends(&key).await;
                        let outcome = match module.switch_wrapup(&key).await {
                            Err(_) => Err(Refusal::new(
                                "internal",
                                "The chat's worker stopped before it answered; send the same request again.",
                                None,
                            )),
                            Ok(answer) => wrapup_answer(answer),
                        };
                        if let Ok(answer) = &outcome {
                            tracing::info!(
                                switch_id = %work.0,
                                outcome = answer["outcome"].as_str().unwrap_or_default(),
                                "ck-mc: harness switch: wrapup.start answered"
                            );
                        }
                        // Settled before it is handed out, as a move
                        // operation's work is ([`Switch::settle`]).
                        module.harness_switch().settle(&work, id, &outcome);
                        let _ = sender.send(Some(outcome));
                    });
                    #[cfg(test)]
                    if super::zero_wait() {
                        super::tests::capture_outcome(&outcome);
                        return Err(wrapup_refusal(SwitchWrapupRefusal::IndexNotReady));
                    }
                    outcome
                }
                (_, Begin::Answer(answer)) => return Ok(answer),
                (_, Begin::Attach(outcome)) => outcome,
                (_, Begin::Start) => unreachable!("start never answers start"),
            }
        }
    };
    #[cfg(test)]
    super::tests::capture_outcome(&outcome);
    let mut outcome = outcome;
    let window = WAIT;
    #[cfg(test)]
    let window = if super::zero_wait() {
        std::time::Duration::ZERO
    } else {
        window
    };
    let waited = tokio::time::timeout(window, outcome.wait_for(Option::is_some))
        .await
        .map(|finished| finished.map(|finished| finished.clone()));
    match waited {
        Ok(Ok(finished)) => finished.expect("waited for an outcome"),
        Ok(Err(_)) => Err(Refusal::new(
            "internal",
            "The chat's worker stopped before it answered; send the same request again.",
            None,
        )),
        // The bring-up goes on in the chat's worker; the next call finds it.
        Err(_) => Err(not_ready(
            "The chat's history is being brought up to date; send the same request again shortly.",
            true,
            None,
        )),
    }
}

/// The app read's params naming `chat`.
fn read_params(chat: &Chat) -> Value {
    json!({"session": chat.session_ref(), "section": "summarizer"})
}

/// `summarizer.read`: exactly what the apps get for the chat's `summarizer`
/// section, from the same read, gate included.
pub(crate) async fn summarizer_read<C>(module: &Module<C>, chat: &Chat) -> Result<Value, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    module
        .app_request("session_data.read", read_params(chat))
        .await
}

/// The chat a `summarizer.watch` or `summarizer.unwatch` request names, or
/// `None` for any other request on the route.
pub fn watch_params(body: &[u8]) -> Option<(bool, Result<Chat, Refusal>)> {
    let (method, params) = wire::decode(body).ok()?;
    let watch = match method.as_str() {
        SUMMARIZER_WATCH => true,
        SUMMARIZER_UNWATCH => false,
        _ => return None,
    };
    let chat = wire::params::<ChatParams>(params).and_then(|params| {
        params.validate()?;
        Ok(params.chat)
    });
    Some((watch, chat))
}

/// One hint on a watching route: the chat whose `summarizer` object changed.
pub fn hint_bytes(chat: &Chat) -> Vec<u8> {
    result_bytes(&json!({"hint": "summarizer", "chat": chat}))
}

/// The answer to `summarizer.unwatch`: whether a watch of the chat on this
/// route was ended.
pub fn unwatch_bytes(ended: bool) -> Vec<u8> {
    result_bytes(&json!({ "unwatched": ended }))
}

/// What the watch compares to tell one change of the `summarizer` object
/// from another: the object itself, or the gate's refusal for the name.
pub(crate) async fn summarizer_state<C>(module: &Module<C>, chat: &Chat) -> Value
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    match summarizer_read(module, chat).await {
        Ok(read) => read["row"].clone(),
        Err(refusal) => json!({"refused": refusal.code}),
    }
}

/// Follow `subscription` (the apps' watch for `chat`) and the gate's
/// changes, and hand `emit` one hint for every change of the chat's
/// `summarizer` object, or of the gate's answer for the name. The apps'
/// watch hints on any change of the chat's rows; the gate tells every hold
/// taken or let go (a switch's, a retire's, an agent-data move's) and every
/// move it learns. Either wakes a fresh read, and only a change of the
/// object is a hint here. Ends when the watch ends or `emit` answers false
/// (the route is gone).
pub(crate) async fn watch_loop<C, F, Fut>(
    module: &Module<C>,
    chat: &Chat,
    mut subscription: crate::app_read::Subscription,
    mut emit: F,
) where
    C: RunnerClient + Router + Send + Sync + 'static,
    F: FnMut(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    use tokio::sync::broadcast::error::RecvError;
    // Followed before the first read, so no change after it is missed.
    let mut gate = module.journal().gate().subscribe_changes();
    let mut last = summarizer_state(module, chat).await;
    #[cfg(test)]
    if let Some(read) = WATCH_FIRST_READ.lock().unwrap().take() {
        let _ = read.send(());
    }
    loop {
        let wake = tokio::select! {
            notice = subscription.recv() => matches!(notice, Ok(Some(_))),
            change = gate.recv() => match change {
                Ok(change) => {
                    if !change.concerns(&chat.harness, &chat.session) {
                        continue;
                    }
                    true
                }
                // Fallen behind: any chat may have changed.
                Err(RecvError::Lagged(_)) => true,
                Err(RecvError::Closed) => false,
            },
        };
        if !wake {
            return;
        }
        #[cfg(test)]
        WATCH_READS.with(|reads| reads.set(reads.get() + 1));
        let now = summarizer_state(module, chat).await;
        if now == last {
            continue;
        }
        last = now;
        if !emit(hint_bytes(chat)).await {
            return;
        }
    }
}

/// A test's signal, sent once a watch has read the chat's state it compares
/// every later read with.
#[cfg(test)]
pub(crate) static WATCH_FIRST_READ: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// A test's count of the reads a watch made after its first, on this
    /// thread (a test's runtime runs its watch on the test's own thread).
    pub(crate) static WATCH_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The subscription a `summarizer.watch` follows: the apps' own watch, for
/// this one chat.
pub(crate) async fn summarizer_subscribe<C>(
    module: &Module<C>,
    chat: &Chat,
) -> Result<crate::app_read::Subscription, Refusal>
where
    C: RunnerClient + Router + Send + Sync + 'static,
{
    module
        .app_watch(
            crate::prefrontal::MODULE_ID.into(),
            json!({"sessions": [chat.session_ref()]}),
        )
        .await
}

#[cfg(test)]
#[path = "wrapup_tests.rs"]
mod tests;
