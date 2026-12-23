//! Thalamus's recorded pairs: the closed messages of one chat, read from the
//! harness and from the sealed file the runner made of them. For this module
//! they are the same messages, so nothing it derives from them may change.

use crate::index::{Extend, Index};
use crate::search::messages::content_of;
use crate::summary::chunk::{build_with, Lines};
use crate::transport::decode_session_entries;
use cortexkit_role_compaction::read::{entry_digest, Entry, ReadPage};

const HARNESSES: [&str; 4] = ["opencode2", "pi", "claude-code", "antigravity"];

fn page(harness: &str, form: &str) -> ReadPage {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/thalamus-sealed-pairs-v1.2")
        .join(harness)
        .join(format!("session-entries.{form}.json"));
    decode_session_entries("sample", &std::fs::read(path).unwrap())
        .unwrap_or_else(|error| panic!("{harness} {form}: {error:?}"))
}

#[test]
fn a_sealed_copy_replaces_the_held_messages_without_a_changed_transcript() {
    for harness in HARNESSES {
        let (held, sealed) = (page(harness, "harness"), page(harness, "sealed"));
        let border = held.entries.last().unwrap().ordinal;
        let mut index = Index::default();
        assert_eq!(
            index.extend_counted(held.entries.clone(), held.token_family.as_deref()),
            Extend::Continued
        );
        // One message after the border, so that none of the closed ones may
        // change as the newest one does.
        let mut newest = held.entries[0].clone();
        newest.ordinal = border + 1;
        newest.mid = "after-the-border".into();
        index.extend_counted([newest.clone()], held.token_family.as_deref());

        index.note_sealed_through(Some(border));
        assert_eq!(
            index.extend_counted(sealed.entries.clone(), sealed.token_family.as_deref()),
            Extend::Continued,
            "{harness}"
        );
        assert_eq!(
            index.entries()[..border as usize],
            sealed.entries,
            "{harness}"
        );
        assert_eq!(index.cursor().unwrap().mid, newest.mid);
        for entry in &sealed.entries {
            assert_eq!(
                entry.digest,
                entry_digest(entry.role.clone(), entry.notice.as_ref(), &entry.parts),
                "{harness} {}",
                entry.ordinal
            );
        }
    }
}

#[test]
fn a_sealed_copy_reads_the_same_in_summaries_and_search() {
    for harness in HARNESSES {
        let (held, sealed) = (
            page(harness, "harness").entries,
            page(harness, "sealed").entries,
        );
        let counter = crate::count::Counter::for_model(None);
        for lines in [Lines::Merged, Lines::PerMessage] {
            let text = |entries: &[Entry]| {
                build_with(entries, 100_000, lines, counter)
                    .unwrap_or_else(|| panic!("{harness}: no text"))
                    .input
            };
            assert_eq!(text(&held), text(&sealed), "{harness}");
        }
        for (held, sealed) in held.iter().zip(&sealed) {
            assert_eq!(content_of(held), content_of(sealed), "{harness}");
            assert_eq!(
                held.parts.iter().map(|part| part.tag).collect::<Vec<_>>(),
                sealed.parts.iter().map(|part| part.tag).collect::<Vec<_>>(),
                "{harness} {}",
                held.ordinal
            );
        }
    }
}
