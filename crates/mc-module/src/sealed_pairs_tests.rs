//! Thalamus's recorded pairs: the closed messages of one chat, read from the
//! harness and from the sealed file the runner made of them. For this module
//! they are the same messages, so nothing it derives from them may change.

use crate::index::{Extend, Index};
use crate::search::messages::content_of;
use crate::summary::chunk::{build_with, Lines};
use crate::transport::decode_session_entries;
use cortexkit_role_compaction::part::{Part, PartBody};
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
            // A call that never got its result is stored as a failed one when
            // its message is sealed, so its line changes with it.
            let text = |entries: &[Entry]| {
                build_with(entries, 100_000, lines, counter)
                    .unwrap_or_else(|| panic!("{harness}: no text"))
                    .input
                    .replace(" (no result)", " (failed)")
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

/// Some harnesses keep a reply's thinking beside the reply, never in the
/// message a model gets, and its entry shows no trace of it. Sealed, the
/// thinking is a block of the stored message that the entry still leaves out,
/// which moves the ids of the parts after it and so the entry's digest.
/// Nothing else may change.
#[test]
fn thinking_beside_a_sealed_reply_changes_only_ids_and_the_entry_digest() {
    let entry = |stem: &str, form: &str| -> (Entry, Option<String>) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/thalamus/sealed-reasoning-entries-v2")
            .join(format!("{stem}.{form}.reply.json"));
        let mut page = decode_session_entries("sample", &std::fs::read(path).unwrap()).unwrap();
        assert_eq!(page.entries.len(), 1);
        (page.entries.remove(0), page.token_family)
    };
    let thinking = |entry: &Entry| {
        let reasoning = |part: &&Part| matches!(part.body, PartBody::Reasoning { .. });
        entry.parts.iter().filter(reasoning).count()
    };
    let counter = crate::count::Counter::for_model(None);
    for stem in ["antigravity", "switched"] {
        for form in ["full", "compact"] {
            let (mut held, _) = entry(&format!("{stem}-in-use"), form);
            let (mut sealed, family) = entry(&format!("{stem}-sealed"), form);
            assert_ne!(held.digest, sealed.digest, "{stem} {form}");
            // A compact page leaves the text out, and the digest covers it.
            if form == "full" {
                assert_eq!(
                    sealed.digest,
                    entry_digest(sealed.role.clone(), sealed.notice.as_ref(), &sealed.parts)
                );
            }
            let ids = |entry: &Entry| -> Vec<String> {
                entry.parts.iter().map(|part| part.id.clone()).collect()
            };
            assert_ne!(ids(&held), ids(&sealed), "{stem} {form}");
            assert_eq!(held.parts.len(), sealed.parts.len(), "{stem} {form}");
            assert_eq!(thinking(&held), thinking(&sealed), "{stem} {form}");

            // What this module names a part by, its number and digest, stays.
            let numbered = |entry: &Entry| -> Vec<_> {
                entry
                    .parts
                    .iter()
                    .filter_map(|part| Some((part.tag?, part.digest.clone())))
                    .collect()
            };
            assert_eq!(numbered(&held), numbered(&sealed), "{stem} {form}");

            assert_eq!(content_of(&held), content_of(&sealed), "{stem} {form}");
            for lines in [Lines::Merged, Lines::PerMessage] {
                let text = |entry: &Entry| {
                    build_with(std::slice::from_ref(entry), 100_000, lines, counter)
                        .map(|chunk| chunk.input)
                };
                assert_eq!(text(&held), text(&sealed), "{stem} {form}");
            }

            // The runner says that the reply is sealed now, so the changed
            // digest is no changed transcript.
            (held.ordinal, sealed.ordinal) = (1, 1);
            let mut newest = held.clone();
            (newest.ordinal, newest.mid) = (2, "after-the-border".into());
            let mut index = Index::default();
            index.extend_counted([held, newest], family.as_deref());
            index.note_sealed_through(Some(1));
            assert_eq!(
                index.extend_counted([sealed.clone()], family.as_deref()),
                Extend::Continued,
                "{stem} {form}"
            );
            assert_eq!(index.entries()[0], sealed);
        }
    }
}
