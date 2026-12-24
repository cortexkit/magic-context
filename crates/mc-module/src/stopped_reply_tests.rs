//! What is left of an answer that a person stopped, as Thalamus recorded it
//! with three harnesses: nothing. The next message has the number that the
//! stopped answer would have had, so this module sees a chat without a gap.

use crate::index::{Extend, Index};
use crate::summary::chunk::{build_with, Lines};
use crate::transport::decode_session_entries;
use cortexkit_role_compaction::read::entry_digest;

#[test]
fn a_stopped_answer_leaves_no_gap_and_no_words() {
    for harness in ["opencode2", "pi", "antigravity"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/thalamus/stopped-reply-v1")
            .join(format!("{harness}-entries.json"));
        let page = decode_session_entries("sample", &std::fs::read(path).unwrap()).unwrap();
        let entries = page.entries;
        for entry in &entries {
            let digest = entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts);
            assert_eq!(entry.digest, digest, "{harness} {}", entry.ordinal);
        }
        assert!(
            (1..).zip(&entries).all(|(at, entry)| entry.ordinal == at),
            "{harness}: message numbers"
        );
        let tags = entries
            .iter()
            .flat_map(|entry| entry.parts.iter().filter_map(|part| part.tag));
        assert!(
            (1..).zip(tags).all(|(at, tag)| tag == at),
            "{harness}: tags"
        );

        let mut index = Index::default();
        assert_eq!(
            index.extend_counted(entries.clone(), page.token_family.as_deref()),
            Extend::Continued,
            "{harness}"
        );
        assert_eq!(index.entries().len(), entries.len(), "{harness}");

        let counter = crate::count::Counter::for_model(None);
        let text = build_with(&entries, 100_000, Lines::PerMessage, counter)
            .unwrap()
            .input;
        for words in ["Half of an answer", "Held partial response"] {
            assert!(!text.contains(words), "{harness}: {text}");
        }
    }
}
