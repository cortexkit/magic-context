use std::path::Path;

use cortexkit_role_compaction::part::{PartBody, ToolStatus};
use cortexkit_role_compaction::read::{ReadPage, Role};
use cortexkit_role_compaction::{ops, wire};

use crate::index::{Extend, Index};
use crate::neutral::carries_part;
use crate::summary::persistent_reasoning_corpus::{corpus, sample};
use crate::tokens;
use crate::transport::{decode_entry_notice, decode_session_entries};

fn page(dir: &Path, run: &str) -> ReadPage {
    let name = format!("{run}.session_entries.json");
    decode_session_entries(run, &sample(dir, &name))
        .unwrap_or_else(|error| panic!("{name}: {error:?}"))
}

fn index_page(page: ReadPage) -> Index {
    let mut index = Index::starting_at(1);
    assert_eq!(
        index.extend_counted(page.entries, page.token_family.as_deref()),
        Extend::Continued
    );
    assert!(index.ends_at(page.head.newest.as_ref()));
    index
}

fn assert_placeholder_parts(index: &Index) {
    let entry = index.at(2).unwrap();
    assert_eq!(entry.parts.len(), 4);
    for (part, (size, cost)) in entry.parts[..3]
        .iter()
        .zip([(101, 26), (82, 21), (101, 26)])
    {
        assert!(matches!(&part.body, PartBody::Opaque(item)
            if item.provider_kind == "openai.persistent_item" && item.size == Some(size)));
        assert!(carries_part(part));
        assert_eq!((part.tag, part.tokens), (None, None));
        assert_eq!(tokens::part(part), cost);
        assert_eq!(tokens::removed_by_summary(part), 0);
    }
    assert_eq!(index.newest_tool_tags(10), [2]);
}

fn assert_clock_parts(index: &Index, status: ToolStatus, with_output: bool) {
    assert_eq!(index.at(2).unwrap().parts.len(), 2);
    assert_eq!(index.newest_tool_tags(10), [3, 2]);
    for (tag, id, name, input, length, cost, text) in [
        (
            2,
            "clock-1",
            "clock.curr_time",
            "{}",
            30,
            20,
            "It is 2026-12-12 21:02:18 UTC.",
        ),
        (
            3,
            "clock-2",
            "clock.sleep",
            r#"{"duration_ms":20}"#,
            42,
            16,
            "Wall time: 0.0220 seconds\nSleep completed.",
        ),
    ] {
        let (entry, part) = index.find_tag(tag).expect("clock call's tagged part");
        assert_eq!(entry.ordinal, 2);
        let PartBody::Tool(tool) = &part.body else {
            panic!("{name}: tagged part is not a tool");
        };
        assert_eq!(tool.call_id, id);
        assert_eq!(tool.name, name);
        assert_eq!(tool.input.as_str(), input);
        assert_eq!(tool.status, status);
        assert_eq!(tool.output.as_deref(), with_output.then_some(text));
        if status == ToolStatus::Completed {
            assert_eq!(tool.output_bytes, Some(length));
            assert_eq!(tokens::tool_result(part, tool), cost);
        } else {
            assert_eq!(tool.output_bytes, None);
        }
    }
}

fn assert_result_entry_and_reply(index: &Index, tag: u64, reply: &str) {
    let result = index.at(3).unwrap();
    assert_eq!(result.role, Role::Assistant);
    assert!(
        result.parts.is_empty(),
        "results belong on the tagged calls"
    );
    let (entry, part) = index.find_tag(tag).expect("tagged reply");
    assert_eq!(entry.ordinal, 4);
    assert!(matches!(&part.body, PartBody::Text { text } if text == reply));
}

#[test]
fn api_entries_keep_opaque_timing_parts_untagged_and_the_partial_reply() {
    let Some(dir) = corpus("1.1") else { return };
    let index = index_page(page(&dir, "api_deadline"));
    assert_placeholder_parts(&index);
    assert_result_entry_and_reply(&index, 3, "Partial findings so far");
}

#[test]
fn chatgpt_entries_keep_clock_calls_with_their_tagged_results() {
    let Some(dir) = corpus("1.1") else { return };
    let index = index_page(page(&dir, "chatgpt"));
    assert_clock_parts(&index, ToolStatus::Completed, true);
    assert_result_entry_and_reply(&index, 4, "Measured; the work took under a second.");
}

fn replay_notices(dir: &Path, run: &str, check: impl Fn(&Index, u64)) {
    let name = format!("{run}.compaction_notices.jsonl");
    let page = page(dir, run);
    let mut index = Index::starting_at(1);
    // The first notice starts at ordinal 2; ordinal 1 was already read.
    assert_eq!(
        index.extend_counted(
            page.entries.into_iter().take(1),
            page.token_family.as_deref()
        ),
        Extend::Continued
    );
    let contents = sample(dir, &name);
    let mut seen = 0;
    for line in std::str::from_utf8(&contents).unwrap().lines() {
        seen += 1;
        // The recording contains only the notice parameters. Add the normal
        // method envelope without changing the recorded parameters.
        let body = format!(r#"{{"method":"compaction.notice","params":{line}}}"#);
        let (method, params) = wire::decode(body.as_bytes())
            .unwrap_or_else(|error| panic!("{name}:{seen}: {error:?}"));
        assert_eq!(method, ops::COMPACTION_NOTICE);
        let notice = decode_entry_notice(run, body.as_bytes(), params)
            .unwrap_or_else(|error| panic!("{name}:{seen}: {error:?}"));
        assert_eq!(notice.seq, seen);
        assert_eq!(
            index.extend_counted(notice.entries, notice.token_family.as_deref()),
            Extend::Continued,
            "{name}:{seen}"
        );
        assert!(index.ends_at(notice.newest.as_ref()), "{name}:{seen}");
        check(&index, seen);
    }
    assert_eq!(seen, 3, "{name}");
}

#[test]
fn api_notices_keep_opaque_timing_parts_through_the_partial_reply() {
    let Some(dir) = corpus("1.1") else { return };
    replay_notices(&dir, "api_deadline", |index, seq| {
        assert_placeholder_parts(index);
        if seq == 3 {
            assert_result_entry_and_reply(index, 3, "Partial findings so far");
        }
    });
}

#[test]
fn chatgpt_notices_settle_clock_calls_without_changing_their_tags() {
    let Some(dir) = corpus("1.1") else { return };
    replay_notices(&dir, "chatgpt", |index, seq| {
        let status = if seq == 1 {
            ToolStatus::Running
        } else {
            ToolStatus::Completed
        };
        assert_clock_parts(index, status, false);
        if seq == 3 {
            assert_result_entry_and_reply(index, 4, "Measured; the work took under a second.");
        }
    });
}
