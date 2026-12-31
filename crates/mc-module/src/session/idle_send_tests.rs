use super::*;
use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
use cortexkit_role_llm_runner::send::{delivered_as, states, Delivered};

#[derive(Default)]
pub(super) struct Notes {
    pub(super) modes: Option<Vec<Mode>>,
    sent: Vec<String>,
    checked: Vec<String>,
    retracted: Vec<(SessionRef, Vec<u8>)>,
    delivered: bool,
    /// The runner's store was exchanged since the send.
    unknowable: bool,
    refuse: bool,
}

impl Notes {
    pub(super) fn send(&mut self, request: SendRequest) -> Result<SendReply, ClientError> {
        if self.modes.is_none() {
            return Err(ClientError::new("no summarizer in these tests"));
        }
        let body = serde_json::to_value(request).unwrap();
        assert_eq!(body["template"]["id"], crate::clock_note::TEMPLATE);
        self.sent.push(body["send_id"].as_str().unwrap().into());
        Ok(SendReply::new(states::PENDING).with_submission_id("submission-clock"))
    }

    pub(super) fn status(&mut self, request: SendStatusRequest) -> Result<SendReply, ClientError> {
        assert_eq!(self.sent.last(), Some(&request.send_id));
        self.checked.push(request.send_id);
        if self.unknowable {
            Err(crate::replaced_outcome_tests::of_a_status())
        } else if self.delivered {
            Ok(SendReply::new(states::FINISHED)
                .with_delivered(Delivered::new(delivered_as::STEP).with_ref("row")))
        } else {
            Ok(SendReply::new(states::PENDING).with_submission_id("submission-clock"))
        }
    }

    pub(super) fn retract(
        &mut self,
        key: &SessionRef,
        request: RetractRequest,
    ) -> Result<RetractReply, ClientError> {
        self.retracted
            .push((key.clone(), serde_json::to_vec(&request).unwrap()));
        if self.refuse {
            Err(ClientError::refused(
                "scope_owner_mismatch",
                "the runner refused withdrawal",
            ))
        } else {
            Ok(serde_json::from_slice(br#""retracted""#).unwrap())
        }
    }
}

async fn tool_turn(f: &Fixture, seq: u64) {
    let ordinal = seq + 4;
    let tool = ToolPart::new(
        format!("call-{ordinal}"),
        "read",
        json!({"path":"README.md"}),
        ToolStatus::Completed,
    )
    .with_output("text");
    let entry = Entry::new(
        ordinal,
        format!("m{ordinal}"),
        Role::Assistant,
        ordinal,
        vec![Part::new("p", PartBody::Tool(tool)).with_tag(ordinal)],
    );
    f.notice(seq, Some(entry), Some(10_000)).await;
}

async fn end(f: &Fixture) {
    assert_eq!(
        f.client()
            .ends
            .wake(None, &crate::agent_data::source::session_ref(f.key())),
        crate::run_ends::Woke::Waits(1)
    );
    f.module.idle_foreground(f.key()).await.unwrap();
}

fn saved(f: &Fixture) -> crate::store::Durable {
    f.module
        .inner
        .store
        .as_ref()
        .unwrap()
        .load(f.key())
        .unwrap()
}

#[tokio::test]
async fn run_end_retracts_a_pending_clock_note_and_the_next_run_gets_one() {
    let f = Fixture::new("head", false).await;
    f.client().notes.lock().unwrap().modes = Some(vec![Mode::ToolResult]);
    tool_turn(&f, 1).await;
    let before = saved(&f);
    assert!(before.clock_note.last_sent_ms.is_some());
    let clock = &serde_json::to_value(before.reminder_records).unwrap()["clock"];
    let first = clock["send_id"].as_str().unwrap().to_owned();
    assert!(first.starts_with("mc.clock_note:counter:"), "{first}");
    assert_eq!(clock["ride_only"]["submission_id"], "submission-clock");

    end(&f).await;
    {
        let notes = f.client().notes.lock().unwrap();
        assert_eq!(notes.checked, [first.as_str()]);
        assert_eq!(
            notes.retracted,
            [(
                f.key().clone(),
                br#"{"submission_id":"submission-clock"}"#.to_vec()
            )]
        );
    }
    assert_eq!(saved(&f).clock_note.last_sent_ms, None);

    tool_turn(&f, 2).await;
    let notes = f.client().notes.lock().unwrap();
    assert_eq!(notes.sent.len(), 2, "{:?}", notes.sent);
    assert_eq!(notes.sent[0], first);
    assert_ne!(notes.sent[1], first);
}

#[tokio::test]
async fn run_end_leaves_a_delivered_clock_note_alone() {
    let f = Fixture::new("head", false).await;
    {
        let mut notes = f.client().notes.lock().unwrap();
        notes.modes = Some(vec![Mode::ToolResult]);
        notes.delivered = true;
    }
    tool_turn(&f, 1).await;
    let before = saved(&f).clock_note;
    end(&f).await;
    assert!(before.last_sent_ms.is_some());
    assert_eq!(saved(&f).clock_note, before);
    let notes = f.client().notes.lock().unwrap();
    assert_eq!(notes.checked.len(), 1);
    assert!(notes.retracted.is_empty());
}

/// On Claude Code a note may land as a turn's system text, too. That also needs
/// a running turn, so it is taken back like the others.
#[tokio::test]
async fn run_end_retracts_a_clock_note_that_may_land_as_system_text() {
    let f = Fixture::new("head", false).await;
    f.client().notes.lock().unwrap().modes = Some(vec![Mode::TurnSystem, Mode::ToolResult]);
    tool_turn(&f, 1).await;
    end(&f).await;
    assert_eq!(f.client().notes.lock().unwrap().retracted.len(), 1);
    assert_eq!(saved(&f).clock_note.last_sent_ms, None);
}

/// The event about a run's end comes over the bus. It can come before the note
/// is sent, or never. The turn's last message says the same.
#[tokio::test]
async fn the_final_answer_takes_a_waiting_clock_note_back() {
    let f = Fixture::new("head", false).await;
    f.client().notes.lock().unwrap().modes = Some(vec![Mode::ToolResult]);
    end(&f).await;
    tool_turn(&f, 1).await;
    assert!(f.client().notes.lock().unwrap().retracted.is_empty());
    let answer = Entry::new(
        6,
        "m6",
        Role::Assistant,
        6,
        vec![Part::new(
            "p",
            PartBody::Text {
                text: "Done.".into(),
            },
        )
        .with_tag(6)],
    );
    f.notice(2, Some(answer), Some(10_000)).await;
    assert_eq!(f.client().notes.lock().unwrap().retracted.len(), 1);
    assert_eq!(saved(&f).clock_note.last_sent_ms, None);
}

#[tokio::test]
async fn a_note_whose_fate_nobody_can_tell_any_more_is_let_go() {
    let f = Fixture::new("head", false).await;
    {
        let mut notes = f.client().notes.lock().unwrap();
        notes.modes = Some(vec![Mode::ToolResult]);
        notes.unknowable = true;
    }
    tool_turn(&f, 1).await;
    let sent = saved(&f).clock_note;
    let log = crate::test_log::capture();
    end(&f).await;
    let after = saved(&f);
    assert!(f.client().notes.lock().unwrap().retracted.is_empty());
    assert!(!after.reminder_records.has_ride_sends());
    assert_eq!(after.clock_note, sent, "it may have arrived");
    assert_eq!(log.count("could not retract an idle tool-result send"), 0);
}

#[tokio::test]
async fn a_runner_refusal_keeps_the_pending_send_and_its_cadence() {
    let f = Fixture::new("head", false).await;
    {
        let mut notes = f.client().notes.lock().unwrap();
        notes.modes = Some(vec![Mode::ToolResult]);
        notes.refuse = true;
    }
    tool_turn(&f, 1).await;
    let before = saved(&f);
    let log = crate::test_log::capture();
    end(&f).await;
    let after = saved(&f);
    assert_eq!(f.client().notes.lock().unwrap().retracted.len(), 1);
    assert_eq!(after.clock_note, before.clock_note);
    assert_eq!(after.reminder_records, before.reminder_records);
    assert_eq!(log.count("could not retract an idle tool-result send"), 1);
}
