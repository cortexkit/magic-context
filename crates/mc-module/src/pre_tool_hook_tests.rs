//! Tool calls that a provider of checks denied or changed before they ran, in
//! Thalamus's recorded `session.entries` answer.

use crate::index::{Extend, Index};
use crate::runner_capabilities::RunnerCapabilities;
use crate::summary::chunk::{build_with, Lines};
use cortexkit_role_compaction::part::PartBody;
use cortexkit_role_compaction::read::entry_digest;

fn sample(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/thalamus/pre-tool-hooks-v1")
        .join(format!("{name}.reply.json"));
    std::fs::read(path).unwrap()
}

/// The harness stores a denied call as a failed one. A summary sees no tool
/// output, so the line of the call has to say that it didn't run.
#[test]
fn a_denied_tool_call_does_not_read_as_done() {
    let page =
        crate::transport::decode_session_entries("sample", &sample("session-entries")).unwrap();
    let mut index = Index::default();
    assert_eq!(
        index.extend_counted(page.entries.clone(), page.token_family.as_deref()),
        Extend::Continued
    );
    for entry in &page.entries {
        assert_eq!(
            entry.digest,
            entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts),
            "{}",
            entry.ordinal
        );
    }
    let PartBody::Tool(denied) = &page.entries[1].parts[0].body else {
        panic!("the second message is the denied call");
    };
    assert_eq!(
        denied.output.as_deref(),
        Some("This project keeps its files. Ask the person first.")
    );
    let counter = crate::count::Counter::for_model(None);
    let text = build_with(&page.entries, 100_000, Lines::PerMessage, counter)
        .unwrap()
        .input;
    let line = "A: TC: Print a probe marker — printf EACH_TOOL";
    assert!(text.contains(&format!("[2] {line} (failed)\n")), "{text}");
    assert!(text.contains(&format!("[5] {line}\n")), "{text}");
}

#[tokio::test]
async fn a_runner_with_checks_before_tools_describes_itself_as_before() {
    let describe = || async { Ok(serde_json::from_slice(&sample("role-describe")).unwrap()) };
    let cache = RunnerCapabilities::default();
    assert!(
        cache
            .turn_system_cleared("runner/opencode2", 1, describe())
            .await
    );
    assert!(cache.notice_keep("runner/opencode2", 1, describe()).await);
}
