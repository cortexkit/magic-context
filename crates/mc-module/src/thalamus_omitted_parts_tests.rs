use super::*;
use crate::neutral::carries_part;
use crate::transport::{decode_entry_notice, decode_session_entries};
use cortexkit_role_compaction::part::{body_digest, ToolStatus};
use cortexkit_role_compaction::read::entry_digest;
use cortexkit_role_compaction::{ops, wire};
use serde_json::json;

const SESSION: &str = "ses_omittedparts";
const ENTRIES: &str = include_str!("../testdata/thalamus/omitted-parts-v1/entries.json");
const NOTICE: &str = include_str!("../testdata/thalamus/omitted-parts-v1/notice.json");
const SETUP: &str = include_str!("../testdata/thalamus/omitted-parts-v1/setup.json");

fn entries() -> ReadPage {
    decode_session_entries(SESSION, ENTRIES.as_bytes()).expect("session.entries sample")
}

fn params(sample: &str, method: &str) -> Value {
    let (decoded_method, params) = wire::decode(sample.as_bytes()).expect("compaction envelope");
    assert_eq!(decoded_method, method);
    params
}

fn setup() -> SetupRequest {
    wire::params(params(SETUP, ops::COMPACTION_SETUP)).expect("compaction.setup sample")
}

#[test]
fn entries_preserves_the_stored_tool_without_numbering_or_counting_it() {
    let page = entries();
    let facts: Vec<_> = page
        .entries
        .iter()
        .flat_map(|entry| {
            entry
                .parts
                .iter()
                .map(|part| (entry.ordinal, &entry.role, carries_part(part), part.tag))
        })
        .collect();
    assert_eq!(
        facts,
        [
            (1, &Role::User, true, Some(1)),
            (2, &Role::Assistant, false, None),
            (3, &Role::User, true, Some(2)),
            (4, &Role::Assistant, true, Some(3)),
        ]
    );
    let entry = &page.entries[1];
    let [part] = entry.parts.as_slice() else {
        panic!("expected one stored part at ordinal 2");
    };
    assert!(part.omitted);
    assert_eq!((part.tag, part.tokens), (None, None));
    let PartBody::Tool(tool) = &part.body else {
        panic!("expected a stored tool part at ordinal 2");
    };
    assert_eq!(tool.status, ToolStatus::Error);
    assert_eq!(tool.call_id, "call_unrun");
    assert_eq!(tool.output_bytes, Some(32));
    assert_eq!(
        tool.output.as_deref(),
        Some("Tool execution interrupted: bash")
    );

    // The stored output has a byte length, but it cannot contribute to request size.
    assert_eq!(tokens::part(part), 0);
    assert_eq!(tokens::tool_result(part, tool), 0);
    assert_eq!(tokens::tool_output(part, tool), 0);
    assert_eq!(tokens::removed_by_summary(part), 0);
    assert_eq!(entry_tokens(entry), 0);
    assert_eq!(entry_removed_tokens(entry), 0);
    let omitted_key = (entry.mid.clone(), part.id.clone());

    let (mut session, _, _, _, _) = fixture();
    assert_eq!(
        session
            .index
            .extend_counted(page.entries, page.token_family.as_deref()),
        Extend::Continued
    );
    assert!(session.index.ends_at(page.head.newest.as_ref()));
    let (costs, head_cost) = session.served_costs(std::iter::empty());
    assert!(!costs.contains_key(&omitted_key));
    assert_eq!(costs.len(), 3);
    assert_eq!(costs.values().sum::<u64>() + head_cost, 27);
}

#[tokio::test]
async fn notice_recounts_the_complete_suffix_and_clears_the_old_stamp_without_a_read() {
    let notice = decode_entry_notice(
        SESSION,
        NOTICE.as_bytes(),
        params(NOTICE, ops::COMPACTION_NOTICE),
    )
    .expect("compaction.notice sample");
    assert!(matches!(
        notice.events.as_slice(),
        [Event::TranscriptChanged {
            from_ordinal: 2,
            ..
        }]
    ));
    assert_eq!(notice.newest.as_ref().unwrap().ordinal, 3);
    let [reply, user] = notice.entries.as_slice() else {
        panic!("expected the two resent entries");
    };
    assert_eq!((reply.ordinal, user.ordinal), (2, 3));
    let [part] = reply.parts.as_slice() else {
        panic!("expected one resent part at ordinal 2");
    };
    assert!(part.omitted);
    let PartBody::Tool(tool) = &part.body else {
        panic!("expected a compact tool part at ordinal 2");
    };
    assert_eq!(tool.output_bytes, Some(32));
    assert!(tool.output.is_none());
    let tool_key = (reply.mid.clone(), part.id.clone());
    let user_mid = user.mid.clone();

    // Re-create the prefix the module had read before the interrupted call settled.
    let mut before = entries().entries;
    before.truncate(2);
    let reply = &mut before[1];
    let tool_part = &mut reply.parts[0];
    let PartBody::Tool(tool) = &mut tool_part.body else {
        panic!("expected a tool part in the prior prefix");
    };
    tool.status = ToolStatus::Running;
    tool.output = None;
    tool.output_bytes = None;
    tool_part.omitted = false;
    tool_part.tag = Some(2);
    tool_part.digest = body_digest(tool_part.seal.clone(), &tool_part.body);
    reply.digest = entry_digest(reply.role.clone(), reply.notice.as_ref(), &reply.parts);
    let prefix = before[0].clone();

    let (mut session, client, route, _, settings) = fixture();
    let mut setup = setup();
    setup.newest = before.last().map(cursor);
    *client.entries.lock().unwrap() = before;
    let features = session.features;
    session
        .setup(&client, &settings, &route, &setup, features)
        .await;
    let (old_reply, old_part) = session.index.find_tag(2).expect("running tool owns tag 2");
    assert_eq!((&old_reply.mid, &old_part.id), (&tool_key.0, &tool_key.1));
    assert!(matches!(&old_part.body, PartBody::Tool(tool) if tool.status == ToolStatus::Running));
    session
        .ctx_reduce(&client, &json!({"drop":"2"}))
        .await
        .unwrap();
    assert_eq!(session.queued, BTreeSet::from([tool_key.clone()]));
    assert!(session.app.stamps.contains_key(&tool_key));
    session.pending_keep = Some(BTreeSet::from([tool_key.clone()]));

    client.reads.lock().unwrap().clear();
    *client.entries.lock().unwrap() = std::iter::once(prefix)
        .chain(notice.entries.clone())
        .collect();
    session.notice(&client, &settings, notice).await;

    let reads = client.reads.lock().unwrap();
    assert!(
        reads.is_empty(),
        "the notice supplied the whole suffix; unexpected session.entries reads: {reads:?}"
    );
    let (_, stored_tool) = session.index.find(&tool_key.0, &tool_key.1).unwrap();
    assert!(stored_tool.omitted);
    assert_eq!((stored_tool.tag, stored_tool.tokens), (None, None));
    let (recounted, _) = session.index.find_tag(2).expect("user part now owns tag 2");
    assert_eq!(recounted.ordinal, 3);
    assert_eq!(recounted.mid, user_mid);
    assert!(!session.app.stamps.contains_key(&tool_key));
    assert!(session.queued.is_empty());
    assert!(session.pending_keep.is_none());
}

#[test]
fn setup_keeps_the_view_anchor_and_can_name_a_newer_entry_than_the_page() {
    let setup = setup();
    assert_eq!(setup.view_anchor, Some(true));
    let (session, _, route, _, _) = fixture();
    let session = Session::new(&route, &setup, session.features, None);
    assert!(session.view_anchor);

    let page = entries();
    assert_eq!(page.head.newest.unwrap().ordinal, 4);
    assert_eq!(setup.newest.unwrap().ordinal, 5);
    // The runner reads the omitted-parts declaration from the module's capability catalog, not from Setup.
    assert!(!SETUP.contains(cortexkit_role_compaction::COMPACTION_OMITTED_PARTS_PROVIDES));
}
