use super::*;
use crate::client::{Child, ClientError};
use cortexkit_role_compaction::media::MediaLimits;
use cortexkit_role_compaction::part::{
    Attachment, AttachmentItem, FileMedia, Part, ToolPart, ToolStatus,
};
use cortexkit_role_compaction::read::{Head, ReadName, ReadPage, Role};
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_compaction::tokens::PartTokens;
use cortexkit_role_llm_runner::run::{RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::SendReply;
use std::collections::VecDeque;
use std::sync::Mutex;

const FAMILY: &str = "test-family";

#[derive(Default)]
struct Runner {
    entries: Mutex<Vec<Entry>>,
    reads: Mutex<Vec<(Detail, Select, usize)>>,
    replies: Mutex<VecDeque<Result<ReadPage, ClientError>>>,
    view: Mutex<Option<View>>,
}

impl Runner {
    fn newest(&self) -> Cursor {
        cursor(self.entries.lock().unwrap().last().unwrap())
    }

    fn take_reads(&self) -> Vec<(Detail, Select, usize)> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
}

impl RunnerClient for Runner {
    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        let reply = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
            let entries = self.entries.lock().unwrap();
            let mut head = Head::new();
            head.newest = entries.last().map(cursor);
            let mut next = None;
            let mut selected: Vec<_> = match &request.select {
                Select::After {
                    after_ordinal,
                    limit,
                } => {
                    let suffix = &entries[after_ordinal.unwrap_or(0) as usize..];
                    let count = suffix.len().min(limit.unwrap_or(u64::MAX) as usize);
                    if count < suffix.len() {
                        next = Some(suffix[count - 1].ordinal);
                    }
                    suffix[..count].to_vec()
                }
                Select::Mids { mids } => entries
                    .iter()
                    .filter(|entry| mids.contains(&entry.mid))
                    .cloned()
                    .collect(),
                other => panic!("unexpected read: {other:?}"),
            };
            // Named replies need not be returned in transcript order.
            if matches!(request.select, Select::Mids { .. }) {
                selected.reverse();
            }
            let mut page = ReadPage::new(selected, head);
            page.next_after = next;
            page.token_family = Some(FAMILY.into());
            Ok(page)
        });
        self.reads.lock().unwrap().push((
            request.detail,
            request.select,
            reply.as_ref().map_or(0, |page| page.entries.len()),
        ));
        reply
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        *self.view.lock().unwrap() = Some(request.view);
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        let mut answer = AppliedViewAnswer::new();
        answer.view = self.view.lock().unwrap().clone();
        Ok(answer)
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("no templates are admitted")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("no child runs")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!("no child runs")
    }
}

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone())
}

fn text(ordinal: u64, role: Role, text: &str) -> Entry {
    let mut part = Part::new("p", PartBody::Text { text: text.into() });
    part.tag = Some(ordinal);
    Entry::new(ordinal, format!("m{ordinal}"), role, ordinal, vec![part])
}

fn call(ordinal: u64, status: ToolStatus) -> Entry {
    let mut tool = ToolPart::new(
        "call",
        "read",
        serde_json::json!({"path":"README"}),
        status.clone(),
    );
    let output_tokens = if status == ToolStatus::Running { 0 } else { 23 };
    if output_tokens != 0 {
        tool.output_bytes = Some(81);
    }
    let mut part = Part::new("p", PartBody::Tool(tool));
    part.tokens = Some(PartTokens::tool(17, output_tokens));
    part.tag = Some(ordinal);
    Entry::new(
        ordinal,
        format!("m{ordinal}"),
        Role::Assistant,
        ordinal,
        vec![part],
    )
}

fn fixture(
    id: &str,
    count: u64,
    running: &[u64],
    db: Option<Arc<ContextDb>>,
) -> (Session, Arc<Runner>, Settings) {
    let route = Route {
        session: SessionRef::new("mock-runner", "mock", id),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let setup = SetupRequest::new(
        "head",
        ModelRef::new("test", "model"),
        1_000_000,
        10_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        vec![],
        1,
    );
    let mut session = Session::new(&route, &setup, Features::NONE, db);
    let runner = Arc::new(Runner::default());
    let entries: Vec<_> = (1..=count)
        .map(|ordinal| {
            if running.contains(&ordinal) {
                call(ordinal, ToolStatus::Running)
            } else {
                let role = if ordinal == count - 2 {
                    Role::Assistant
                } else {
                    Role::User
                };
                text(ordinal, role, "words of the transcript")
            }
        })
        .collect();
    session.index.extend_counted(entries.clone(), Some(FAMILY));
    session.limits.page_entries = Some(512);
    *runner.entries.lock().unwrap() = entries;
    let settings = Settings {
        memory_enabled: false,
        ..Settings::default()
    };
    (session, runner, settings)
}

async fn omitted(session: &mut Session, runner: &Runner, settings: &Settings) {
    let mut notice = NoticeRequest::new(session.seq + 1, session.conditions.clone())
        .with_newest(runner.newest());
    notice.applied_view = runner.view.lock().unwrap().as_ref().map(View::applied);
    session.notice(runner, settings, notice).await;
}

fn named(ordinals: &[u64]) -> Select {
    Select::Mids {
        mids: ordinals
            .iter()
            .map(|ordinal| format!("m{ordinal}"))
            .collect(),
    }
}

fn range(after_ordinal: u64) -> Select {
    Select::After {
        after_ordinal: Some(after_ordinal),
        limit: Some(512),
    }
}

#[tokio::test]
async fn omitted_notice_reads_only_the_old_call_and_tail_even_when_the_tip_advances() {
    let (mut session, runner, settings) = fixture("long", 2_002, &[2], None);
    for (tail, append) in [(3, false), (4, true)] {
        if append {
            runner
                .entries
                .lock()
                .unwrap()
                .push(text(2_003, Role::User, "an omitted append"));
        }
        omitted(&mut session, &runner, &settings).await;
        let reads = runner.take_reads();
        assert_eq!(
            reads.iter().map(|(_, _, entries)| entries).sum::<usize>(),
            1 + tail
        );
        assert_eq!(
            reads,
            [
                (Detail::Compact, named(&[2]), 1),
                (Detail::Compact, range(1_999), tail)
            ]
        );
        assert_eq!(session.search_mark().reconcile, Some(2_000));
        assert!(session.index.ends_at(Some(&runner.newest())));
    }
}

#[tokio::test]
async fn omitted_notice_batches_calls_but_uses_a_range_above_the_named_limit() {
    let (mut session, runner, settings) = fixture("two", 20, &[2, 4], None);
    session.limits.select_max = Some(2);
    omitted(&mut session, &runner, &settings).await;
    assert_eq!(
        runner.take_reads(),
        [
            (Detail::Compact, named(&[2, 4]), 2),
            (Detail::Compact, range(17), 3)
        ]
    );
    session.limits.select_max = Some(1);
    omitted(&mut session, &runner, &settings).await;
    assert_eq!(runner.take_reads(), [(Detail::Compact, range(1), 19)]);
}

#[tokio::test]
async fn omitted_notice_missing_or_edited_call_falls_back_to_the_transcript() {
    for missing in [true, false] {
        let (mut session, runner, settings) = fixture("diverged", 20, &[2], None);
        let mut changed = text(2, Role::Assistant, "replacement words at the held ordinal");
        if missing {
            changed.mid = "replacement-id".into();
        }
        runner.entries.lock().unwrap()[1] = changed;
        omitted(&mut session, &runner, &settings).await;
        let reads = runner.take_reads();
        assert_eq!(
            reads[..2],
            [
                (Detail::Compact, named(&[2]), usize::from(!missing)),
                (Detail::Compact, range(1), 19)
            ]
        );
        let mut fresh = Index::default();
        fresh.extend_counted(runner.entries.lock().unwrap().clone(), Some(FAMILY));
        assert!(session.index_ready);
        assert_eq!(
            serde_json::to_value(session.index.entries()).unwrap(),
            serde_json::to_value(fresh.entries()).unwrap()
        );
        assert_eq!(session.search_mark().reconcile, Some(2));
    }
}

/// A runner that can't say what became of an old message doesn't stop the
/// chat: the range from that message on is read instead.
#[tokio::test]
async fn omitted_notice_reads_the_range_when_a_name_stays_unanswered() {
    let (mut session, runner, settings) = fixture("unanswered", 20, &[2], None);
    let mut renamed = call(2, ToolStatus::Completed);
    renamed.mid = "m2-after-a-restart".into();
    runner.entries.lock().unwrap()[1] = renamed;
    let unanswered = || {
        let mut page = ReadPage::new(vec![], Head::new());
        page.unanswered = Some(vec![ReadName::Mid("m2".into())]);
        Ok(page)
    };
    runner
        .replies
        .lock()
        .unwrap()
        .extend([unanswered(), unanswered()]);
    omitted(&mut session, &runner, &settings).await;
    assert_eq!(
        runner.take_reads()[..3],
        [
            (Detail::Compact, named(&[2]), 0),
            (Detail::Compact, named(&[2]), 0),
            (Detail::Compact, range(1), 19)
        ]
    );
    assert!(session.index_ready);
    assert_eq!(session.index.at(2).unwrap().mid, "m2-after-a-restart");
    // Nothing runs on the old message any more, so its name isn't asked again.
    omitted(&mut session, &runner, &settings).await;
    assert_eq!(runner.take_reads(), [(Detail::Compact, range(17), 3)]);
}

#[tokio::test]
async fn omitted_notice_failed_named_read_keeps_the_index_and_retries_by_name() {
    for error in [
        ClientError::new("connection dropped"),
        ClientError::refused("transient", "read refused"),
    ] {
        let (mut session, runner, settings) = fixture("retry", 20, &[2, 4], None);
        let before = format!("{:?}", session.index);
        let completed = call(2, ToolStatus::Completed);
        runner.entries.lock().unwrap()[1] = completed.clone();
        // A partial answer followed by a failed retry must not land the
        // first call or drop the second call from the next notice's read.
        let mut partial = ReadPage::new(vec![completed], Head::new());
        partial.unanswered = Some(vec![ReadName::Mid("m4".into())]);
        partial.token_family = Some(FAMILY.into());
        runner
            .replies
            .lock()
            .unwrap()
            .extend([Ok(partial), Err(error)]);
        omitted(&mut session, &runner, &settings).await;
        assert!(!session.index_ready);
        assert_eq!(format!("{:?}", session.index), before);
        assert_eq!(
            runner.take_reads(),
            [
                (Detail::Compact, named(&[2, 4]), 1),
                (Detail::Compact, named(&[4]), 0)
            ]
        );
        omitted(&mut session, &runner, &settings).await;
        assert!(session.index_ready);
        assert_eq!(
            runner.take_reads(),
            [
                (Detail::Compact, named(&[2, 4]), 2),
                (Detail::Compact, range(17), 3)
            ]
        );
        assert_eq!(
            session
                .index
                .running_entries()
                .map(|entry| entry.ordinal)
                .collect::<Vec<_>>(),
            [4]
        );
    }
}

fn summarized(session: &mut Session, ranges: &[(u64, u64)]) {
    session.features.summarizer = true;
    session.summaries.replace(
        ranges
            .iter()
            .enumerate()
            .map(|(i, &(start, end))| StoredCompartment {
                sequence: i as i64 + 1,
                start_message: start as i64,
                end_message: end as i64,
                start_message_id: format!("m{start}"),
                end_message_id: format!("m{end}"),
                title: "Past work".into(),
                content: "Past work covered in the summary.".into(),
                ..Default::default()
            })
            .collect(),
    );
    session.head_stale = true;
    session.fold_due = true;
}

#[tokio::test]
async fn omitted_notice_applies_completed_and_error_results_once_and_releases_the_cut() {
    for status in [ToolStatus::Completed, ToolStatus::Error] {
        let (mut session, runner, settings) = fixture("resolved", 20, &[2], None);
        assert_eq!(super::super::entry_tokens(session.index.at(2).unwrap()), 17);
        runner.entries.lock().unwrap()[1] = call(2, status.clone());
        omitted(&mut session, &runner, &settings).await;
        let held = session.index.at(2).unwrap();
        assert!(matches!(&held.parts[0].body, PartBody::Tool(tool) if tool.status == status));
        assert_eq!(super::super::entry_tokens(held), 40);
        assert_eq!(session.index.find_tag(2).unwrap().0.ordinal, 2);
        assert_eq!(session.index.running_entries().count(), 0);
        assert_eq!(session.search_mark().reconcile, Some(2));
        omitted(&mut session, &runner, &settings).await;
        assert_eq!(super::super::entry_tokens(session.index.at(2).unwrap()), 40);
        assert_eq!(session.search_mark().reconcile, Some(18));

        summarized(&mut session, &[(1, 16)]);
        let (view, _) = session.build(&settings, None, false, None);
        assert!(view
            .unwrap()
            .edits
            .iter()
            .any(|edit| matches!(&edit.op, EditOp::Cut { through } if through == "m16")));
    }
}

#[tokio::test]
async fn omitted_notice_rechecks_media_limits_when_a_named_result_brings_an_image() {
    let (mut session, runner, settings) = fixture("named-image", 20, &[2], None);
    session.conditions.rules.media = Some(MediaLimits::new().with_request_bytes(1_000));
    omitted(&mut session, &runner, &settings).await;
    let compact_reads = [
        (Detail::Compact, named(&[2]), 1),
        (Detail::Compact, range(17), 3),
    ];
    assert_eq!(runner.take_reads(), compact_reads);
    assert!(session.image_outputs.is_empty());

    let tool = ToolPart::new(
        "call",
        "read",
        serde_json::json!({"path":"README"}),
        ToolStatus::Completed,
    )
    .with_output("the image caption")
    .with_output_bytes(17)
    .with_attachments(vec![Attachment::new(
        "image",
        AttachmentItem::File(FileMedia::inline("image/png", Some(1_500))),
    )]);
    let result = Entry::new(
        2,
        "m2",
        Role::Assistant,
        2,
        vec![Part::new("p", PartBody::Tool(tool)).with_tag(2)],
    );
    let mut compact = result.clone();
    let PartBody::Tool(tool) = &mut compact.parts[0].body else {
        unreachable!()
    };
    tool.output = None;
    let mut head = Head::new();
    head.newest = Some(runner.newest());
    runner.entries.lock().unwrap()[1] = result;
    runner
        .replies
        .lock()
        .unwrap()
        .push_back(Ok(ReadPage::new(vec![compact], head)));

    omitted(&mut session, &runner, &settings).await;
    assert_eq!(
        runner.take_reads(),
        [
            compact_reads[0].clone(),
            compact_reads[1].clone(),
            (Detail::Full, named(&[2]), 1)
        ]
    );
    assert_eq!(
        session.image_outputs.get(&("m2".into(), "p".into())),
        Some(&"the image caption".into())
    );
}

#[tokio::test]
async fn omitted_notices_warn_once_per_chat_only_when_the_cut_holds_200_summarized_messages() {
    let log = crate::test_log::capture();
    let warning = "a running tool call keeps summarized messages in the request";
    let (mut session, runner, settings) = fixture("warn-once", 205, &[2], None);
    summarized(&mut session, &[(1, 201)]);
    omitted(&mut session, &runner, &settings).await;
    assert!(!log.text().contains(warning));
    assert_eq!(session.cut, Some(1));
    summarized(&mut session, &[(1, 202)]);
    omitted(&mut session, &runner, &settings).await;
    assert_eq!(session.cut, Some(1));
    let (mut restarted, runner, _) = fixture("warn-once", 205, &[2], None);
    summarized(&mut restarted, &[(1, 202)]);
    omitted(&mut restarted, &runner, &settings).await;
    let logs = log.text();
    let lines: Vec<_> = logs.lines().filter(|line| line.contains(warning)).collect();
    assert_eq!(lines.len(), 1, "{logs}");
    assert!(
        lines[0].contains("WARN")
            && lines[0].contains("ordinal=2")
            && lines[0].contains("summarized_messages=200"),
        "{}",
        lines[0]
    );
    assert_eq!(
        logs.matches("the cut stops before a message whose tool call is still running")
            .count(),
        3
    );
}

#[tokio::test]
async fn omitted_notice_does_not_warn_for_unsummarized_messages_in_a_gap() {
    let log = crate::test_log::capture();
    let (mut session, runner, settings) = fixture("warn-gap", 256, &[2], None);
    // The summaries reach 250 messages past the call, but the gap leaves
    // only 75 covered messages on each side of it after the call.
    summarized(&mut session, &[(1, 77), (178, 252)]);
    omitted(&mut session, &runner, &settings).await;
    assert_eq!(session.cut, Some(1));
    let logs = log.text();
    assert!(logs.contains("the cut stops before a message whose tool call is still running"));
    assert!(
        !logs.contains("a running tool call keeps summarized messages in the request"),
        "{logs}"
    );
}

#[tokio::test]
async fn omitted_notice_search_writes_the_named_result_even_when_the_view_cuts_past_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = Arc::new(ContextDb::create_for_tests(&path).unwrap());
    let (mut session, runner, settings) = fixture("search-cut", 20, &[2], Some(db));
    let mut conn = rusqlite::Connection::open(&path).unwrap();
    crate::search::messages::index(&mut conn, "mock", "search-cut", session.index.entries())
        .unwrap();
    conn.execute_batch(
        "CREATE TABLE source_writes (ordinal INTEGER);
         CREATE TRIGGER source_updated AFTER UPDATE ON message_history_source
             BEGIN INSERT INTO source_writes VALUES (NEW.message_ordinal); END;
         CREATE TRIGGER source_inserted AFTER INSERT ON message_history_source
             BEGIN INSERT INTO source_writes VALUES (NEW.message_ordinal); END;
         CREATE TRIGGER source_deleted AFTER DELETE ON message_history_source
             BEGIN INSERT INTO source_writes VALUES (OLD.message_ordinal); END;",
    )
    .unwrap();
    let worker = crate::search::background::Background::new(runner.clone(), path, Arc::default());
    let writes = || {
        conn.prepare("SELECT DISTINCT ordinal FROM source_writes ORDER BY ordinal")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    omitted(&mut session, &runner, &settings).await;
    worker.mark(&session.key.clone(), session.search_mark());
    worker.idle(&session.key).await.unwrap();
    assert!(writes().is_empty());

    summarized(&mut session, &[(1, 16)]);
    let result = call(2, ToolStatus::Completed);
    runner.entries.lock().unwrap()[1] = result.clone();
    omitted(&mut session, &runner, &settings).await;
    assert_eq!(session.cut, Some(16));
    assert!(session.index.at(2).is_none());
    let mark = session.search_mark();
    assert_eq!(mark.reconcile, Some(2));
    worker.mark(&session.key, mark);
    worker.idle(&session.key).await.unwrap();
    assert_eq!(writes(), [2]);
    let version: String = conn.query_row(
        "SELECT source_version FROM message_history_source WHERE session_id='search-cut' AND message_ordinal=2", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(version, result.digest);
}
