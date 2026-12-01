use super::*;
use cortexkit_role_compaction::part::{FileMedia, ToolPart, ToolStatus};
use cortexkit_role_compaction::read::{HostFrame, NoticeOrigin};
use cortexkit_role_compaction::tokens::PartTokens;
use cortexkit_role_llm_runner::attribution::host_frames::{
    CLAUDE_CODE_MID_TURN, CLAUDE_CODE_MID_TURN_HEAD, CLAUDE_CODE_MID_TURN_TAIL,
};
use serde_json::json;

fn candidate(role: Role, body: PartBody, count: PartTokens) -> Entry {
    let mut part = Part::new("p", body).with_tag(2);
    part.tokens = Some(count);
    Entry::new(2, "candidate", role, 0, vec![part])
}

fn file() -> Entry {
    candidate(
        Role::User,
        PartBody::File(FileMedia::inline("text/plain", Some(10_000))),
        PartTokens::count(3_000),
    )
}

fn read() -> Entry {
    tool("read")
}

fn tool(name: &str) -> Entry {
    candidate(
        Role::Assistant,
        PartBody::Tool(ToolPart::new("c2", name, json!({}), ToolStatus::Completed)),
        PartTokens::tool(10, 3_000),
    )
}

fn transcript(session: &mut Session, middle: Entry) {
    session.index.extend_counted(
        [text(1, "task"), middle, text(3, "more work")],
        Some("test"),
    );
}

async fn assert_not_queued(session: &mut Session, client: &Client, expected: &str) {
    let queued = session.queued.clone();
    assert!(!session.nudges.grace_pending);
    assert_eq!(
        session
            .ctx_reduce(client, &json!({"drop":"2"}))
            .await
            .unwrap(),
        expected
    );
    assert_eq!(session.queued, queued);
    assert!(!session.nudges.grace_pending);
}

fn assert_not_measured(session: &Session) {
    let edited = session.edited(None);
    let measurement = crate::nudges::measure(
        &lanes::Context {
            index: &session.index,
            edited: &edited,
            protected_tools: &Default::default(),
            keep_first_message: session.features.keep_first_message,
            signed_floor: None,
        },
        None,
        &session.queued,
        session.cut,
    );
    assert_eq!(measurement.u, 0);
    assert_eq!(measurement.outputs, 0);
    assert_eq!(measurement.notices, 0);
    assert!(measurement.hints.is_empty());
}

#[tokio::test]
async fn ctx_reduce_kept_notice() {
    let (mut session, client, _, _, _) = fixture();
    transcript(
        &mut session,
        candidate(
            Role::User,
            PartBody::Text {
                text: "owner words".into(),
            },
            PartTokens::count(3_000),
        )
        .with_notice(NoticeOrigin::new("core").with_keep(true)),
    );
    assert_not_queued(
        &mut session,
        &client,
        "Skipped: §2§ is a kept notice from the person.",
    )
    .await;
    assert_not_measured(&session);
}

#[tokio::test]
async fn ctx_reduce_file_in_protected_message() {
    let (mut session, client, _, _, _) = fixture();
    let mut framed = file();
    framed.parts.push(Part::new(
        "words",
        PartBody::Text {
            text: format!("{CLAUDE_CODE_MID_TURN_HEAD}Keep these words{CLAUDE_CODE_MID_TURN_TAIL}")
                .into(),
        },
    ));
    let framed = framed
        .with_host_frame(
            HostFrame::new(
                "words",
                CLAUDE_CODE_MID_TURN,
                CLAUDE_CODE_MID_TURN_HEAD.len() as u32,
                CLAUDE_CODE_MID_TURN_TAIL.len() as u32,
            ),
            true,
        )
        .unwrap();
    transcript(&mut session, framed);
    assert_not_queued(
        &mut session,
        &client,
        "Skipped: §2§ is a file in a protected message.",
    )
    .await;
    assert_not_measured(&session);
}

#[tokio::test]
async fn ctx_reduce_self_stamp() {
    let (mut session, client, _, _, _) = fixture();
    transcript(&mut session, tool("MCP_Ctx_Reduce"));
    assert_not_queued(
        &mut session,
        &client,
        "1 was a ctx_reduce call; leave those alone, they are cleaned up automatically.",
    )
    .await;
    assert_not_measured(&session);
}

#[tokio::test]
async fn ctx_reduce_empty_provider_framing() {
    let (mut session, client, _, _, _) = fixture();
    transcript(
        &mut session,
        candidate(
            Role::Assistant,
            PartBody::Text { text: " \n".into() },
            PartTokens::count(300),
        )
        .with_notice(NoticeOrigin::new("runner")),
    );
    assert_not_queued(
        &mut session,
        &client,
        "Skipped: §2§ is provider framing, nothing to reclaim.",
    )
    .await;
    assert_not_measured(&session);
}

#[tokio::test]
async fn ctx_reduce_before_cut_rejects_the_whole_call() {
    let (mut session, client, _, _, _) = fixture();
    transcript(&mut session, read());
    session.cut = Some(2);
    assert_not_queued(
        &mut session,
        &client,
        "Error: Conflicting operations — §2§ is from before compaction.",
    )
    .await;
    assert_eq!(
        session
            .ctx_reduce(&client, &json!({"drop":"2,3"}))
            .await
            .unwrap(),
        "Error: Conflicting operations — §2§ is from before compaction."
    );
    assert!(session.queued.is_empty());
    assert_not_measured(&session);
}

#[tokio::test]
async fn ctx_reduce_already_queued_still_acknowledges_the_tag() {
    let (mut session, client, _, _, _) = fixture();
    transcript(&mut session, read());
    session.queued.insert(("candidate".into(), "p".into()));
    assert_not_queued(&mut session, &client, "1 tag stamped.").await;
    assert_not_measured(&session);
}

#[tokio::test]
async fn ctx_reduce_kept_first_message_still_acknowledges_the_tag() {
    let (mut session, client, _, _, _) = fixture();
    session.features.keep_first_message = true;
    let first = Entry::new(1, "candidate", Role::User, 0, file().parts);
    session.index.extend_counted([first], Some("test"));
    assert_not_queued(&mut session, &client, "1 tag stamped.").await;
    assert_not_measured(&session);
}

#[tokio::test]
async fn ctx_reduce_applied_edit_still_acknowledges_the_tag() {
    let (mut session, client, _, _, settings) = fixture();
    transcript(&mut session, file());
    assert_eq!(
        session
            .ctx_reduce(&client, &json!({"drop":"2"}))
            .await
            .unwrap(),
        "1 tag stamped."
    );
    let applied = session.build(&settings, None, true, None).0.unwrap();
    session.accept(applied.clone());
    session.settle_unconfirmed(Some(&applied.applied()), &[]);
    assert!(session.edited(None).covers("candidate", "p"));
    assert!(session.queued.is_empty());
    session.nudges.grace_pending = false;
    assert_not_queued(&mut session, &client, "1 tag stamped.").await;
    assert_not_measured(&session);
}
