//! The raw-message lane: the message index in `mc.db` and the search over it.
//!
//! Rows are keyed by the session id they were first written under
//! ([`crate::storage_name`]) and message number (the runner's one-based
//! ordinal), as the plugin keys them, so an imported session can search any
//! index rows carried over from the plugin. How far a session is indexed
//! (`message_history_index`) is kept under its current id. Only user and
//! assistant text (including words sent through a tool) is indexed; tool
//! output, reasoning, notices and agent relays are not.

use std::borrow::Cow;
use std::cell::{Ref, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::part::PartBody;
use cortexkit_role_compaction::read::{Entry, Role};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::spoken::{self, Format};
use crate::storage_name::{rows_through, rows_through_id, storage_of, StorageId, StorageName};

use super::text::{
    contains_probe_verbatim, indexable_content, indexable_fragments, matched_snippet, preview,
    relaxed_fts_query, sanitize_fts_query,
};

#[path = "message_excerpt.rs"]
mod excerpt;
#[path = "message_row_map.rs"]
pub mod row_map;
use row_map::{delete_mapped, LegacyRows};

/// Messages indexed in one transaction, so a long first catch-up never holds
/// the write lock long.
const INDEX_BATCH: usize = 200;
/// On a real store, one transaction of 200 large messages held the writer
/// for up to 205 ms; at 256 KiB of indexed text per transaction it held for
/// at most 32 ms. An oversized message cannot be split. The mover cuts saved
/// units using the text it sees when planning; a replay transaction can
/// exceed this cap by what one unit's rows grew before the move took hold.
pub const INDEX_TEXT_BYTES: usize = 256 * 1024;
const RECONCILE_MAX_ROWS: usize = 100;
const RECONCILE_TARGET: Duration = Duration::from_millis(25);
// Leave time for SQLite to commit the work done so far.
const RECONCILE_WRITE_WINDOW: Duration = Duration::from_millis(20);
/// Reciprocal-rank-fusion constant for the query and its probes.
const RRF_K: f64 = 60.0;
/// A probe whose literal a message holds verbatim earns one extra first-place
/// list appearance.
const VERBATIM_RANK_BONUS: f64 = 1.0 / RRF_K;
/// A probe matching a large share of the session counts for less:
/// `1 / (1 + 100 · df/N)`.
const IDF_FALLOFF: f64 = 100.0;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn role_name(entry: &Entry) -> &str {
    if crate::neutral::has_verified_host_frames(entry) {
        "user"
    } else {
        entry.role.as_str()
    }
}

/// What `entry` adds to the index, or empty.
pub fn content_of(entry: &Entry) -> String {
    let (parts, separator) = indexed_parts(entry);
    parts
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join(separator)
}

fn indexed_parts(entry: &Entry) -> (Vec<(&str, String)>, &'static str) {
    let mut frames = crate::neutral::verified_host_frames(entry).peekable();
    if frames.peek().is_some() {
        let ordinary_user =
            entry.role == Role::User && entry.notice.is_none() && entry.speaks_for.is_none();
        // The search index holds one row per stored message, not per part, so
        // every frame's words go into that one row.
        let parts = crate::neutral::all_parts(entry)
            .filter_map(|part| {
                let text = if frames.peek().is_some_and(|(id, _)| *id == part.id) {
                    let (_, words) = frames.next().expect("peeked frame");
                    super::text::collapse_whitespace(words)
                } else if ordinary_user && crate::neutral::host_part(entry, part).is_none() {
                    let PartBody::Text { text } = &part.body else {
                        return None;
                    };
                    indexable_content(true, &[text.as_str()])
                } else {
                    return None;
                };
                (!text.is_empty()).then(|| {
                    (
                        part.id.as_str(),
                        excerpt::indexed_fragment(text, part.omitted),
                    )
                })
            })
            .collect();
        return (parts, " ");
    }
    if entry.notice.is_some() || entry.speaks_for.is_some() {
        return (Vec::new(), " / ");
    }
    let texts: Vec<_> = crate::neutral::authored_parts(entry)
        .filter_map(|part| {
            let text = match &part.body {
                PartBody::Text { text } => Cow::Borrowed(text.as_str()),
                PartBody::Tool(tool) if entry.role == Role::Assistant => {
                    Cow::Owned(spoken::spoken_text(tool, Format::Words)?)
                }
                _ => return None,
            };
            Some((text, part))
        })
        .collect();
    let borrowed: Vec<_> = texts.iter().map(|(text, _)| text.as_ref()).collect();
    let parts = indexable_fragments(entry.role == Role::User, &borrowed)
        .map(|(i, text)| {
            let part = texts[i].1;
            (
                part.id.as_str(),
                excerpt::indexed_fragment(text, part.omitted),
            )
        })
        .collect();
    (parts, " / ")
}

/// Indexed words that are still visible, or only partly visible, after
/// applying the runner's confirmed edits. Ids prevent an old row at a
/// reused ordinal from being mistaken for the message that is in view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Visibility {
    pub whole: BTreeMap<i64, String>,
    partial: BTreeMap<i64, PartialMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PartialMessage {
    id: String,
    hidden: String,
    shown: String,
}

impl Visibility {
    pub fn from_whole(messages: impl IntoIterator<Item = (i64, String)>) -> Self {
        Self {
            whole: messages.into_iter().collect(),
            partial: BTreeMap::new(),
        }
    }

    /// `edited` says whether the view took a part of `entry` away or changed
    /// it. A part that was never sent to the model (an omitted one) belongs
    /// to neither side: without it the message is judged as if it had never
    /// had that part.
    pub fn record(
        &mut self,
        entry: &Entry,
        edited: impl Fn(&cortexkit_role_compaction::part::Part) -> bool,
    ) {
        let number = entry.ordinal as i64;
        let (gone, shown): (Vec<_>, Vec<_>) =
            crate::neutral::carried_parts(entry).partition(|part| edited(part));
        if shown.is_empty() {
            return;
        }
        if gone.is_empty() {
            self.whole.insert(number, entry.mid.clone());
            return;
        }
        let (parts, separator) = indexed_parts(entry);
        let join = |of: &[&cortexkit_role_compaction::part::Part]| {
            parts
                .iter()
                .filter(|(id, _)| of.iter().any(|part| part.id == *id))
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join(separator)
        };
        let (hidden, shown) = (join(&gone), join(&shown));
        if hidden.is_empty() {
            self.whole.insert(number, entry.mid.clone());
        } else if !shown.is_empty() {
            self.partial.insert(
                number,
                PartialMessage {
                    id: entry.mid.clone(),
                    hidden,
                    shown,
                },
            );
        }
    }

    pub(super) fn hidden_text(&self, number: i64, id: &str) -> Option<&str> {
        self.partial
            .get(&number)
            .filter(|part| part.id == id)
            .map(|part| part.hidden.as_str())
    }
}

#[cfg(test)]
#[path = "messages_tests.rs"]
mod reach_tests;

#[cfg(test)]
#[path = "messages_ranking_tests.rs"]
mod ranking_tests;

#[cfg(test)]
#[path = "reconcile_tests.rs"]
mod reconcile_tests;

#[cfg(test)]
#[path = "messages_statement_tests.rs"]
mod statement_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "message_row_map_tests.rs"]
pub mod row_map_tests;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::{Connection, Entry, IndexGeneration, StorageId};
    use mc_db::local_moves::LocalMoveHold;

    pub fn set_watermark(
        conn: &Connection,
        harness: &str,
        session: &str,
        number: i64,
    ) -> rusqlite::Result<()> {
        super::set_watermark(conn, harness, session, number)
    }

    pub fn read_hold(
        conn: &Connection,
        harness: &str,
        session: &str,
    ) -> rusqlite::Result<Option<LocalMoveHold>> {
        super::read_hold(conn, harness, session)
    }

    pub fn delete_mapped(
        conn: &Connection,
        id: &StorageId,
        from: i64,
        through: i64,
    ) -> rusqlite::Result<bool> {
        super::row_map::delete_mapped(conn, id, from, through)
    }

    pub fn index_with_generation(
        conn: &mut Connection,
        generation: &IndexGeneration,
        harness: &str,
        session: &str,
        entries: &[Entry],
    ) -> rusqlite::Result<()> {
        super::index_with_generation(conn, generation, harness, session, entries).map(|_| ())
    }

    pub fn reconcile(
        conn: &mut Connection,
        generation: &IndexGeneration,
        harness: &str,
        session: &str,
        entries: &[Entry],
    ) -> rusqlite::Result<()> {
        super::reconcile(conn, generation, harness, session, entries).map(|_| ())
    }

    pub fn forget_with_generation(
        conn: &mut Connection,
        generation: &IndexGeneration,
        harness: &str,
        session: &str,
        from: u64,
    ) -> rusqlite::Result<()> {
        super::forget_with_generation(conn, generation, harness, session, from)
    }
}

#[cfg(test)]
#[path = "text_budget_tests.rs"]
mod text_budget_tests;

#[cfg(test)]
mod attribution_tests {
    use super::*;
    use cortexkit_role_compaction::part::{Part, ToolPart, ToolStatus};

    fn fragment(id: &str, text: &str, omitted: bool) -> Part {
        let mut part = Part::new(id, PartBody::Text { text: text.into() });
        part.omitted = omitted;
        part
    }

    fn fragment_hits(conn: &Connection, words: &str) -> Vec<MessageHit> {
        search(
            conn,
            &StorageName::own("mock", "s"),
            &Query {
                text: words,
                limit: 5,
                probes: &[],
                dates: None,
                visible: None,
            },
            i64::MAX,
            false,
            &Reach::Mapped,
        )
    }

    #[test]
    fn omitted_message_search_labels_only_the_words_a_model_never_saw() {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let entry = Entry::new(
            1,
            "answer",
            Role::Assistant,
            0,
            vec![
                fragment("full", "I verified the checksum", false),
                fragment("cut", "the zirconium migration finished cleanly", true),
            ],
        );
        index(&mut conn, "mock", "s", &[entry]).unwrap();
        for term in ["zirconium", "checksum"] {
            let hits = fragment_hits(&conn, term);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].content, "I verified the checksum /\n(not sent to the model)\nthe zirconium migration finished cleanly");
        }
    }

    #[test]
    fn omitted_message_search_labels_an_entire_cut_reply_without_indexing_the_label() {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let entry = Entry::new(
            1,
            "cut",
            Role::Assistant,
            0,
            vec![fragment(
                "cut",
                "the zirconium migration finished cleanly",
                true,
            )],
        );
        index(&mut conn, "mock", "s", &[entry]).unwrap();
        let hits = fragment_hits(&conn, "zirconium migration");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].content,
            "(not sent to the model)\nthe zirconium migration finished cleanly"
        );
        for term in ["model", "sent"] {
            assert!(fragment_hits(&conn, term).is_empty());
        }
    }

    #[test]
    fn omitted_message_search_keeps_the_label_when_the_excerpt_starts_inside_a_part() {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let long = format!("{}zirconium resolution", "Earlier words. ".repeat(200));
        let entry = Entry::new(
            1,
            "cut",
            Role::Assistant,
            0,
            vec![fragment("cut", &long, true)],
        );
        index(&mut conn, "mock", "s", &[entry]).unwrap();
        let hits = fragment_hits(&conn, "zirconium");
        let content = &hits[0].content;
        assert!(
            content.starts_with("(not sent to the model)\n…"),
            "{content}"
        );
        assert!(content.contains("zirconium resolution"), "{content}");
        assert!(super::super::text::utf16_len(content) <= super::super::text::PREVIEW_LIMIT);
    }

    #[test]
    fn omitted_message_search_reconciles_settled_words_without_a_new_digest() {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let running = Part::new(
            "call",
            PartBody::Tool(ToolPart::new(
                "call",
                "say",
                serde_json::json!({"text": "the zirconium check passed"}),
                ToolStatus::Running,
            )),
        );
        let before = Entry::new(1, "reply", Role::Assistant, 0, vec![running]);
        index(&mut conn, "mock", "s", std::slice::from_ref(&before)).unwrap();
        assert_eq!(
            fragment_hits(&conn, "zirconium")[0].content,
            "the zirconium check passed"
        );
        let mut settled = before;
        let part = &mut settled.parts[0];
        let PartBody::Tool(tool) = &mut part.body else {
            unreachable!()
        };
        tool.status = ToolStatus::Error;
        part.omitted = true;
        // Keep the old digest here to isolate content-based reconciliation.
        // In a live session the runner's transcript-change notice also
        // invalidates the search index from the changed message on.
        reconcile(
            &mut conn,
            &IndexGeneration::default(),
            "mock",
            "s",
            &[settled],
        )
        .unwrap();
        let hits = fragment_hits(&conn, "zirconium");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].content,
            "(not sent to the model)\nthe zirconium check passed"
        );
    }

    #[test]
    fn omission_does_not_hide_stored_text_from_the_message_index() {
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../../mc-module/testdata/omitted-parts/omitted-parts-born.json"
        ))
        .unwrap();
        let entry = serde_json::from_value(vector["entries"][1].clone()).unwrap();
        assert_eq!(
            excerpt::labeled_excerpt(&content_of(&entry), "file").as_deref(),
            Some("(not sent to the model)\nI will read the file.")
        );
    }

    #[test]
    fn host_frame_search_reprojects_the_held_system_row_as_user_words() {
        use cortexkit_role_compaction::{
            part::{Part, PartBody},
            read::{Entry, HostFrame, Role},
        };
        use cortexkit_role_llm_runner::attribution::host_frames::{
            CLAUDE_CODE_MID_TURN, CLAUDE_CODE_MID_TURN_HEAD as HEAD,
            CLAUDE_CODE_MID_TURN_TAIL as TAIL,
        };
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let words = "Please keep the sapphire branch";
        let entry = Entry::new(
            1,
            "steer",
            Role::System,
            1,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: format!("{HEAD}{words}{TAIL}").into(),
                },
            )],
        );
        super::index(&mut conn, "mock", "s", std::slice::from_ref(&entry)).unwrap();
        let digest = entry.digest.clone();
        let marked = entry
            .with_host_frame(
                HostFrame::new(
                    "p",
                    CLAUDE_CODE_MID_TURN,
                    HEAD.len() as u32,
                    TAIL.len() as u32,
                ),
                true,
            )
            .unwrap();
        assert_eq!(marked.digest, digest);
        super::reconcile(&mut conn, &Default::default(), "mock", "s", &[marked]).unwrap();
        let hits = super::app_page(&conn, &StorageId::own("s"), "sapphire", 0, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].role, "user");
        assert_eq!(hits[0].content, words);
        assert!(super::app_page(&conn, &StorageId::own("s"), "alongside", 0, 10).is_empty());
        assert!(super::app_page(&conn, &StorageId::own("s"), "working", 0, 10).is_empty());
    }

    #[test]
    fn host_parts_search_reconcile_refreshes_unchanged_digest() {
        use cortexkit_role_compaction::{
            part::{Part, PartBody},
            read::{Entry, HostPart, Role},
        };
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        let mut entry = Entry::new(
            1,
            "mixed",
            Role::User,
            0,
            vec![
                Part::new(
                    "p",
                    PartBody::Text {
                        text: "actual instruction".into(),
                    },
                ),
                Part::new(
                    "host",
                    PartBody::Text {
                        text: "hostmarker".into(),
                    },
                ),
            ],
        );
        // The index has already seen the bytes before the runner serves host facts.
        super::index(&mut conn, "mock", "s", std::slice::from_ref(&entry)).unwrap();
        entry.host_parts = vec![HostPart::new("host")];
        super::reconcile(
            &mut conn,
            &Default::default(),
            "mock",
            "s",
            std::slice::from_ref(&entry),
        )
        .unwrap();
        assert_eq!(super::content_of(&entry), "actual instruction");
        assert!(super::app_page(&conn, &StorageId::own("s"), "hostmarker", 0, 10).is_empty());
        assert_eq!(
            super::app_page(&conn, &StorageId::own("s"), "instruction", 0, 10).len(),
            1
        );
    }

    #[test]
    fn speaks_for_words_are_not_indexed_as_a_persons_message() {
        use cortexkit_role_compaction::part::{Part, PartBody};
        use cortexkit_role_compaction::read::{Entry, Role};
        let mut entry = Entry::new(
            1,
            "brief",
            Role::User,
            0,
            vec![Part::new(
                "p",
                PartBody::Text {
                    text: "Find the retry implementation".into(),
                },
            )],
        );
        assert!(!super::content_of(&entry).is_empty());
        entry.speaks_for =
            Some(serde_json::from_value(serde_json::json!({"agent_id":"lead-agent"})).unwrap());
        assert!(super::content_of(&entry).is_empty());
    }
}

pub fn content_hash(content: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

/// The session's index watermark: all ordinals through it have been processed,
/// but the ranges in `mc_db::search_gaps` may not have source rows.
pub fn watermark(conn: &Connection, session: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT last_indexed_ordinal FROM message_history_index WHERE session_id = ?1",
            params![session],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn indexed_corpus(conn: &Connection, session: &str, cutoff: i64) -> i64 {
    let through = watermark(conn, session).unwrap_or(0).min(cutoff).max(0) as u64;
    let skipped: u64 = mc_db::search_gaps::read(conn, session)
        .unwrap_or_default()
        .into_iter()
        .filter(|gap| gap.first <= through)
        .map(|gap| gap.through.min(through) - gap.first + 1)
        .sum();
    through.saturating_sub(skipped) as i64
}

fn delete_from(
    conn: &Connection,
    name: &StorageName,
    from_number: i64,
    legacy: &LegacyRows,
) -> rusqlite::Result<bool> {
    let mapped = delete_mapped(conn, name.id(), from_number, i64::MAX)?;
    let (_, legacy) = legacy.delete(conn, name.id(), from_number, i64::MAX, usize::MAX)?;
    conn.execute(
        "DELETE FROM message_history_source WHERE session_id = ?1 AND message_ordinal >= ?2",
        params![name.id(), from_number],
    )?;
    Ok(mapped || legacy)
}

pub(super) fn set_watermark(
    conn: &Connection,
    harness: &str,
    session: &str,
    number: i64,
) -> rusqlite::Result<()> {
    // `updated_at` stays as it was inserted: nothing here reads it, and two
    // indexes contain it, which a new value rewrites with every message. Even
    // setting it to its old value would.
    conn.execute(
        "INSERT INTO message_history_index (session_id, last_indexed_ordinal, dirty_floor_ordinal, updated_at, harness)
         VALUES (?1, ?2, 0, ?3, ?4)
         ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal = excluded.last_indexed_ordinal",
        params![session, number, now_ms(), harness],
    )?;
    Ok(())
}

/// Setup checks the supplied entries after a restart without rebuilding unchanged
/// rows. Changes to an older tool's result still refresh its source digest.
pub(super) fn reconcile(
    conn: &mut Connection,
    generation: &IndexGeneration,
    harness: &str,
    session: &str,
    entries: &[Entry],
) -> rusqlite::Result<WriteOutcome> {
    reconcile_batches(
        conn,
        generation,
        harness,
        session,
        entries,
        INDEX_TEXT_BYTES,
    )
}

/// Run Setup's reconcile writer directly on a closed store copy.
#[cfg(feature = "context-db-timing")]
pub fn reconcile_for_timing(
    conn: &mut Connection,
    harness: &str,
    session: &str,
    entries: &[Entry],
) -> rusqlite::Result<()> {
    reconcile(conn, &IndexGeneration::default(), harness, session, entries).map(|_| ())
}

fn reconcile_batches(
    conn: &mut Connection,
    generation: &IndexGeneration,
    harness: &str,
    session: &str,
    entries: &[Entry],
    byte_limit: usize,
) -> rusqlite::Result<WriteOutcome> {
    reconcile_batches_with_policy(
        conn, generation, harness, session, entries, byte_limit, false,
    )
}

/// Refresh messages still at the same indexed coordinates. A named read
/// does not prove which message belongs there after a transcript replacement.
pub(super) fn reconcile_named(
    conn: &mut Connection,
    generation: &IndexGeneration,
    harness: &str,
    session: &str,
    entries: &[Entry],
) -> rusqlite::Result<WriteOutcome> {
    reconcile_batches_with_policy(
        conn,
        generation,
        harness,
        session,
        entries,
        INDEX_TEXT_BYTES,
        true,
    )
}

fn reconcile_batches_with_policy(
    conn: &mut Connection,
    generation: &IndexGeneration,
    harness: &str,
    session: &str,
    entries: &[Entry],
    byte_limit: usize,
    existing_only: bool,
) -> rusqlite::Result<WriteOutcome> {
    let Some(name) = storage_of(conn, harness, session)? else {
        return Ok(WriteOutcome::Stopped(LEFT_BEHIND));
    };
    let mark = watermark(conn, session)?.max(0) as u64;
    let gaps = mc_db::search_gaps::read(conn, session)?;
    let mut changed = Vec::new();
    {
        let mut source = conn.prepare_cached(
            "SELECT message_id,source_version,normalized_content_hash,role FROM message_history_source WHERE session_id=?1 AND message_ordinal=?2",
        )?;
        for entry in entries.iter().filter(|entry| entry.ordinal <= mark) {
            let gap = gaps.partition_point(|gap| gap.through < entry.ordinal);
            if gaps.get(gap).is_some_and(|gap| gap.first <= entry.ordinal) {
                continue;
            }
            let stored: Option<(String, String, String, String)> = source
                .query_row(params![name.id(), entry.ordinal as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()?;
            if existing_only && stored.as_ref().is_none_or(|(mid, ..)| mid != &entry.mid) {
                continue;
            }
            if stored.as_ref().is_none_or(|(mid, digest, hash, role)| {
                mid != &entry.mid
                    || digest != &entry.digest
                    || role != role_name(entry)
                    || hash != &content_hash(&content_of(entry))
            }) {
                changed.push(entry);
            }
        }
    }

    // Each commit replaces source, FTS and mapping together. On retry the
    // source versions identify which entries already committed, independently
    // of the watermark (which still describes how much is indexed).
    let mut changed = changed.into_iter().map(PreparedEntry::new).peekable();
    let mut prepared = VecDeque::new();
    let mut limit = RECONCILE_MAX_ROWS;
    let mut legacy = None;
    loop {
        let count = fill_batch(&mut prepared, &mut changed, limit, byte_limit);
        if count == 0 {
            break;
        }
        let legacy = match &mut legacy {
            Some(legacy) => legacy,
            slot => slot.insert(generation.legacy_rows(conn, name.id())?),
        };
        #[cfg(test)]
        let wrapper_started = Instant::now();
        let (reconcile, timing) = crate::write_lock_timing::immediate(conn, |tx| {
            match write_name(tx, harness, session)? {
                Err(hold) => return Ok(Err(Some(hold))),
                Ok(now) if now != name => return Ok(Err(None)),
                Ok(_) => (),
            }
            let started = Instant::now();
            let mut index_changed = false;
            let mut rows = 0;
            let mut text_bytes = 0;
            while rows < count {
                let prepared = prepared.pop_front().unwrap();
                let entry = prepared.entry;
                if !existing_only
                    || tx
                        .prepare_cached(
                            "SELECT 1 FROM message_history_source
                         WHERE session_id=?1 AND message_ordinal=?2 AND message_id=?3",
                        )?
                        .exists(params![name.id(), entry.ordinal as i64, entry.mid])?
                {
                    index_changed |= replace_reconciled(tx, &name, &prepared, legacy)?;
                }
                rows += 1;
                text_bytes += prepared.indexed().len();
                if reconcile_budget_used(started) {
                    break;
                }
            }
            // Pair this commit with the reader's first SQLite read, just
            // like IndexGeneration::commit does for the other writers.
            let advance_generation = index_changed.then(|| generation.lock());
            #[cfg(test)]
            reconcile_tests::wrote(started);
            Ok(Ok((rows, text_bytes, advance_generation)))
        })?;
        let (rows, _text_bytes, advance_generation) = match reconcile {
            Ok(written) => written,
            Err(Some(hold)) => return Ok(WriteOutcome::Stopped(hold)),
            // The rows compared above are no longer this chat's.
            Err(None) => {
                return reconcile_batches_with_policy(
                    conn,
                    generation,
                    harness,
                    session,
                    entries,
                    byte_limit,
                    existing_only,
                )
            }
        };
        if let Some(mut generation) = advance_generation {
            *generation += 1;
        }
        #[cfg(test)]
        reconcile_tests::timing(timing.held, timing.commit, wrapper_started.elapsed());
        #[cfg(any(test, feature = "context-db-timing"))]
        if let Some(sample) = timing.search_sample {
            sample.save("search/reconcile", rows, _text_bytes);
        }

        limit = reconcile_batch_size(rows, timing.held);
        if !prepared.is_empty() || changed.peek().is_some() {
            // Give waiting writers a chance to acquire the lock before this
            // dedicated thread starts another immediate transaction.
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(WriteOutcome::Written)
}

fn reconcile_budget_used(started: Instant) -> bool {
    #[cfg(test)]
    if text_budget_tests::ignore_reconcile_clock() {
        return false;
    }
    started.elapsed() >= RECONCILE_WRITE_WINDOW
}

fn reconcile_batch_size(rows: usize, held: Duration) -> usize {
    let proposed = rows as u128 * RECONCILE_TARGET.as_nanos() / held.as_nanos().max(1);
    proposed.clamp(1, (rows * 2).min(RECONCILE_MAX_ROWS) as u128) as usize
}

/// Take over the new digest of a message whose searchable text is as stored,
/// and leave its text row and map entry alone. `false` when there is more to
/// write. An answer is indexed while its tool call runs, and the call's result
/// changes its digest but not its words.
///
/// Moving a chat to another runner can join several messages' texts into one
/// (`move_renumber`). It then stores an empty version, because the text may no
/// longer be the one the hash names. A message with words but without its text
/// row, one without words but with such a row, and a number held by two
/// messages are repaired by writing everything again.
///
/// The map entry can lack the message's time: text imported from the plugin
/// has none when the plugin never knew it, and the clean-up of the map leaves
/// it empty. It is filled in here, because the digest taken over makes the
/// message count as up to date, and a dated search leaves out a message
/// without a time.
fn same_text(
    tx: &Connection,
    name: &StorageName,
    prepared: &PreparedEntry<'_>,
) -> rusqlite::Result<bool> {
    let entry = prepared.entry;
    let taken_over =
        tx.prepare_cached(
            "UPDATE message_history_source SET source_version=?4
         WHERE session_id=?1 AND message_ordinal=?2 AND message_id=?3 AND source_version<>''
           AND normalized_content_hash=?5 AND role=?6
           AND NOT EXISTS (SELECT 1 FROM message_history_source other
               WHERE other.session_id=?1 AND other.message_ordinal=?2 AND other.message_id<>?3)
           AND ?7=EXISTS (SELECT 1 FROM message_fts_rowid_map map CROSS JOIN message_history_fts fts
               WHERE map.session_id=?1 AND map.message_ordinal=?2
                 AND fts.rowid=map.fts_rowid AND fts.session_id=?1)",
        )?
        .execute(params![
            name.id(),
            entry.ordinal as i64,
            entry.mid,
            entry.digest.to_string(),
            content_hash(&prepared.content),
            role_name(entry),
            !prepared.content.is_empty()
        ])? > 0;
    if taken_over {
        tx.prepare_cached(
            "UPDATE message_fts_rowid_map SET message_time_ms=?3
             WHERE session_id=?1 AND message_ordinal=?2 AND message_time_ms IS NOT ?3",
        )?
        .execute(params![
            name.id(),
            entry.ordinal as i64,
            entry.written_at as i64
        ])?;
    }
    Ok(taken_over)
}

fn replace_reconciled(
    tx: &Connection,
    name: &StorageName,
    prepared: &PreparedEntry<'_>,
    legacy: &LegacyRows,
) -> rusqlite::Result<bool> {
    let entry = prepared.entry;
    let number = entry.ordinal as i64;
    if same_text(tx, name, prepared)? {
        return Ok(false);
    }
    let mut index_changed = delete_mapped(tx, name.id(), number, number)?;
    index_changed |= legacy.delete(tx, name.id(), number, number, usize::MAX)?.1;
    tx.execute(
        "DELETE FROM message_history_source WHERE session_id=?1 AND message_ordinal=?2",
        params![name.id(), number],
    )?;
    Ok(index_changed | insert(tx, name, prepared)?)
}

/// Repair only the read prefix of a recorded gap, without rolling the index
/// watermark back over the already indexed suffix.
pub(super) fn restore_gap_page(
    conn: &mut Connection,
    generation: &IndexGeneration,
    key: &cortexkit_role_compaction::read::SessionRef,
    gap: mc_db::search_gaps::Gap,
    entries: &[Entry],
) -> rusqlite::Result<Option<WriteOutcome>> {
    let Some(name) = storage_of(conn, &key.harness, &key.session)? else {
        return Ok(Some(WriteOutcome::Stopped(LEFT_BEHIND)));
    };
    let legacy = generation.legacy_rows(conn, name.id())?;
    let prepared: Vec<_> = entries.iter().map(PreparedEntry::new).collect();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    match write_name(&tx, &key.harness, &key.session)? {
        Err(hold) => {
            end_stopped(tx, hold)?;
            return Ok(Some(WriteOutcome::Stopped(hold)));
        }
        Ok(now) if now != name => return Ok(None),
        Ok(_) => (),
    }
    let through = entries.last().expect("a restored page has entries").ordinal;
    if !mc_db::search_gaps::restore_prefix(&tx, &key.session, gap, through)? {
        return Ok(None);
    }
    for entry in &prepared {
        replace_reconciled(&tx, &name, entry, &legacy)?;
    }
    generation.commit(tx, true)?;
    Ok(Some(WriteOutcome::Written))
}

fn insert(
    conn: &Connection,
    name: &StorageName,
    prepared: &PreparedEntry<'_>,
) -> rusqlite::Result<bool> {
    let session = name.id();
    let entry = prepared.entry;
    let content = &prepared.content;
    let number = entry.ordinal as i64;
    let role = role_name(entry);
    // Each statement is prepared once per connection and reused: preparing
    // it anew for every message also compiles any trigger on its table,
    // which made a bulk index several times slower while a retire's fence
    // stood.
    let source_timing = crate::notice_cost_timing::span("search.source_insert");
    conn.prepare_cached(
        "INSERT INTO message_history_source
            (session_id, message_id, message_ordinal, source_version, normalized_content_hash, role, harness, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(session_id, message_id) DO UPDATE SET
            message_ordinal = excluded.message_ordinal, source_version = excluded.source_version,
            normalized_content_hash = excluded.normalized_content_hash, role = excluded.role,
            updated_at = excluded.updated_at",
    )?
    .execute(params![session, entry.mid, number, entry.digest.to_string(), content_hash(content), role, name.harness(), now_ms()])?;
    drop(source_timing);
    if content.is_empty() {
        return delete_mapped(conn, session, number, number);
    }
    let fts_timing = crate::notice_cost_timing::span("search.fts_insert");
    conn.prepare_cached(
        "INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        session,
        number,
        entry.mid,
        role,
        prepared.indexed()
    ])?;
    drop(fts_timing);
    let _timing = crate::notice_cost_timing::span("search.rowid_insert");
    let rowid = conn.last_insert_rowid();
    let mapped = conn
        .prepare_cached(
            "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(session_id, message_ordinal) DO NOTHING",
        )?
        .execute(params![session, number, rowid, entry.written_at as i64])?;
    if mapped == 0 {
        // A dangling pointer can happen to name the row just inserted; in
        // that case refresh the pointer without deleting the new text.
        conn.prepare_cached(
            "DELETE FROM message_history_fts
            WHERE rowid=(SELECT fts_rowid FROM message_fts_rowid_map
                         WHERE session_id=?1 AND message_ordinal=?2)
              AND session_id=?1 AND CAST(message_ordinal AS INTEGER)=?2 AND rowid<>?3",
        )?
        .execute(params![session, number, rowid])?;
        conn.prepare_cached(
            "UPDATE message_fts_rowid_map SET fts_rowid = ?3, message_time_ms = ?4
             WHERE session_id = ?1 AND message_ordinal = ?2",
        )?
        .execute(params![session, number, rowid, entry.written_at as i64])?;
    }
    Ok(mapped == 0)
}

/// Bring the session's index level with `entries` (the session's messages
/// in order). Messages past the watermark are added, and the newest indexed
/// one is replaced when its text changed, since a reply grows while its turn
/// runs. Work is split into short transactions.
pub fn index(
    conn: &mut Connection,
    harness: &str,
    session: &str,
    entries: &[Entry],
) -> rusqlite::Result<()> {
    index_with_generation(conn, &IndexGeneration::default(), harness, session, entries).map(|_| ())
}

#[derive(Debug)]
pub(super) enum WriteOutcome {
    Written,
    Stopped(mc_db::local_moves::LocalMoveHold),
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static LEGACY_WRITER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static AFTER_BATCH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `hook` on this thread once, right after the indexer's next write
/// transaction commits and before it opens the following one, so a test can
/// put another writer between the two.
#[cfg(any(test, feature = "test-support"))]
pub fn after_next_index_commit(hook: Box<dyn FnOnce()>) {
    AFTER_BATCH.with_borrow_mut(|slot| *slot = Some(hook));
}

/// Let tests write the search rows an older indexer could leave: under the
/// original name while the mover holds the chat, or beside another harness's.
#[cfg(any(test, feature = "test-support"))]
pub fn as_pre_fence_indexer<T>(index: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            LEGACY_WRITER.set(false);
        }
    }
    assert!(!LEGACY_WRITER.replace(true));
    let _reset = Reset;
    index()
}

#[cfg(any(test, feature = "test-support"))]
pub fn reconcile_for_move_test(
    conn: &mut Connection,
    harness: &str,
    session: &str,
    entries: &[Entry],
) -> rusqlite::Result<()> {
    reconcile(conn, &IndexGeneration::default(), harness, session, entries).map(|_| ())
}

/// Whether nothing may be written for the chat now, asked once at the start
/// of each of the indexer's write transactions, before its first write: a
/// retire is deleting the chat, deleted it or parked its delete, or a local
/// move holds its name or took it away. Either answer makes the caller
/// write nothing and drop the chat's queued work. The full-text table is
/// virtual and cannot carry the retire fence's trigger, so this question is
/// what keeps a deleted chat's text out of it.
pub(super) fn write_hold(
    tx: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Option<mc_db::local_moves::LocalMoveHold>> {
    // Runs no statement unless a retire's fence may stand in this process;
    // a refused write is then counted on the chat's retire row, as the
    // fence's triggers count theirs.
    if mc_db::closed_chats::message_text_fenced(tx, session)? {
        return Ok(Some(mc_db::local_moves::LocalMoveHold::Retired));
    }
    move_hold(tx, harness, session)
}

/// What a write for a chat's name left behind by a switch answers: its rows
/// belong to the chat that went on ([`crate::storage_name`]).
pub(super) const LEFT_BEHIND: mc_db::local_moves::LocalMoveHold =
    mc_db::local_moves::LocalMoveHold::Away;

pub fn index_owner(conn: &Connection, session: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT harness FROM message_history_index WHERE session_id = ?1")?
        .query_row([session], |row| row.get::<_, Option<String>>(0))
        .optional()
        .map(Option::flatten)
}

/// Older writers could mix sources even when the owner row names this chat.
pub fn mixed_sources(conn: &Connection, name: &StorageName) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM message_history_source WHERE session_id = ?1 AND harness <> ?2)",
    )?
    .query_row(params![name.id(), name.harness()], |row| row.get(0))
}

/// The watermark belongs to the current chat; source rows carry the storage
/// harness, which can differ after a switch.
pub fn other_owner(
    conn: &Connection,
    harness: &str,
    name: &StorageName,
    owner: Option<&str>,
) -> rusqlite::Result<bool> {
    Ok(owner.is_some_and(|owner| owner != harness)
        || (name.chat() != name.session()
            && index_owner(conn, name.session())?.is_some_and(|owner| owner != name.harness())))
}

/// [`write_hold`]'s question, and the name the chat's index rows are stored
/// under when it may write them. Every transaction that writes the message
/// tables asks, since a move in another process changes both answers.
pub(super) fn write_name(
    tx: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Result<StorageName, mc_db::local_moves::LocalMoveHold>> {
    if let Some(hold) = write_hold(tx, harness, session)? {
        return Ok(Err(hold));
    }
    let Some(name) = storage_of(tx, harness, session)? else {
        return Ok(Err(LEFT_BEHIND));
    };
    #[cfg(any(test, feature = "test-support"))]
    if LEGACY_WRITER.get() {
        return Ok(Ok(name));
    }
    let owner = index_owner(tx, name.chat())?;
    if other_owner(tx, harness, &name, owner.as_deref())?
        || (owner.is_none() && mixed_sources(tx, &name)?)
    {
        return Ok(Err(mc_db::local_moves::LocalMoveHold::IndexOwned));
    }
    Ok(Ok(name))
}

/// End a write transaction that [`write_hold`] stopped. On a retire's
/// answer `write_hold` counted the refused write on the chat's retire row,
/// and only that count is committed; a move's answer wrote nothing, and the
/// transaction ends without a write.
pub(super) fn end_stopped(
    tx: rusqlite::Transaction<'_>,
    hold: mc_db::local_moves::LocalMoveHold,
) -> rusqlite::Result<()> {
    if hold == mc_db::local_moves::LocalMoveHold::Retired {
        tx.commit()
    } else {
        drop(tx);
        Ok(())
    }
}

/// [`write_hold`]'s question asked before any write transaction, so a held
/// chat costs no runner read and no write lock. It writes nothing: the
/// write transaction asks again and counts.
pub(super) fn read_hold(
    conn: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Option<mc_db::local_moves::LocalMoveHold>> {
    if mc_db::closed_chats::chat_closed_while_fenced(conn, session)? {
        return Ok(Some(mc_db::local_moves::LocalMoveHold::Retired));
    }
    let held = move_hold(conn, harness, session)?;
    if held.is_some() {
        return Ok(held);
    }
    let Some(name) = storage_of(conn, harness, session)? else {
        return Ok(Some(LEFT_BEHIND));
    };
    let owner = index_owner(conn, name.chat())?;
    Ok(other_owner(conn, harness, &name, owner.as_deref())?
        .then_some(mc_db::local_moves::LocalMoveHold::IndexOwned))
}

fn move_hold(
    tx: &Connection,
    harness: &str,
    session: &str,
) -> rusqlite::Result<Option<mc_db::local_moves::LocalMoveHold>> {
    use mc_db::local_moves::SetupMoves;
    #[cfg(any(test, feature = "test-support"))]
    if LEGACY_WRITER.get() {
        return Ok(None);
    }
    let key = cortexkit_role_compaction::read::SessionRef::new("", harness, session);
    SetupMoves::read_in(tx, &key)
        .map(|moves| moves.local_hold())
        .map_err(|detail| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some(detail),
            )
        })
}

pub(super) fn index_with_generation(
    conn: &mut Connection,
    generation: &IndexGeneration,
    harness: &str,
    session: &str,
    entries: &[Entry],
) -> rusqlite::Result<WriteOutcome> {
    index_batches(
        conn,
        generation,
        harness,
        session,
        entries,
        INDEX_TEXT_BYTES,
    )
}

fn index_batches(
    conn: &mut Connection,
    generation: &IndexGeneration,
    harness: &str,
    session: &str,
    entries: &[Entry],
    byte_limit: usize,
) -> rusqlite::Result<WriteOutcome> {
    let _timing = crate::notice_cost_timing::span("search.index");
    let mark = watermark(conn, session)?;
    let start = entries.partition_point(|entry| (entry.ordinal as i64) < mark);
    let mut pending = entries[start..].iter().map(PreparedEntry::new).peekable();
    let mut prepared = VecDeque::new();
    let mut stopped = false;
    loop {
        let count = fill_batch(&mut prepared, &mut pending, INDEX_BATCH, byte_limit);
        if count == 0 {
            break;
        }
        let boundary = |mark| {
            prepared
                .iter()
                .take(count)
                .any(|p| p.entry.ordinal as i64 == mark)
        };
        #[cfg(any(test, feature = "context-db-timing"))]
        let clock;
        // The rows the map lacks, with the name they were looked up under.
        let load = |conn: &Connection| -> rusqlite::Result<Option<(StorageName, LegacyRows)>> {
            storage_of(conn, harness, session)?
                .map(|name| {
                    let rows = generation.legacy_rows(conn, name.id())?;
                    Ok((name, rows))
                })
                .transpose()
        };
        let before = watermark(conn, session)?;
        let collect = boundary(before)
            && match storage_of(conn, harness, session)? {
                Some(name) => !row_map::has_number(conn, name.id(), before)?,
                None => false,
            };
        let mut legacy = if collect { load(conn)? } else { None };
        let (tx, name, legacy, mut mark) = loop {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            #[cfg(any(test, feature = "context-db-timing"))]
            let started = crate::search_write_timing::Clock::start();
            let name = match write_name(&tx, harness, session)? {
                Ok(name) => name,
                Err(hold) => {
                    end_stopped(tx, hold)?;
                    return Ok(WriteOutcome::Stopped(hold));
                }
            };
            let mark = watermark(&tx, session)?;
            let chosen = if !boundary(mark) || row_map::has_number(&tx, name.id(), mark)? {
                Some(LegacyRows::default())
            } else {
                legacy
                    .take()
                    .filter(|(read, _)| *read == name)
                    .map(|(_, rows)| rows)
            };
            if let Some(chosen) = chosen {
                #[cfg(any(test, feature = "context-db-timing"))]
                {
                    clock = started;
                }
                break (tx, name, chosen, mark);
            }
            drop(tx);
            // A concurrent writer moved the boundary to an unmapped number,
            // or a move changed where the chat's rows are. Load the chat's
            // candidates off-lock, then recheck both.
            legacy = load(conn)?;
        };
        let mut index_changed = false;
        #[cfg(any(test, feature = "context-db-timing"))]
        let (mut rows, mut text_bytes) = (0, 0);
        for prepared in prepared.drain(..count) {
            let entry = prepared.entry;
            let number = entry.ordinal as i64;
            if number < mark {
                continue;
            }
            if number > mark + 1 {
                // The watermark only moves over contiguous messages; ck-mc's
                // view does not hold the missing ones, so stop here.
                tracing::debug!(target: "mc_module::search::messages",
                    %session,
                    last_indexed = %mark,
                    next_message = %number,
                    "ck-mc: session: search index stops at a gap in the messages"
                );
                stopped = true;
                break;
            }
            if number == mark {
                let lookup_timing = crate::notice_cost_timing::span("search.boundary_lookup");
                let stored: Option<(String, String, String)> = tx
                    .query_row(
                        "SELECT message_id, normalized_content_hash, role FROM message_history_source
                          WHERE session_id = ?1 AND message_ordinal = ?2",
                        params![name.id(), number],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                drop(lookup_timing);
                if stored.is_some_and(|(mid, hash, role)| {
                    mid == entry.mid
                        && role == role_name(entry)
                        && hash == content_hash(&prepared.content)
                }) {
                    continue;
                }
                index_changed |= delete_from(&tx, &name, number, &legacy)?;
                mc_db::search_gaps::truncate(&tx, session, entry.ordinal)?;
            }
            index_changed |= insert(&tx, &name, &prepared)?;
            #[cfg(any(test, feature = "context-db-timing"))]
            {
                rows += 1;
                text_bytes += prepared.indexed().len();
            }
            mark = number;
        }
        set_watermark(&tx, harness, session, mark)?;
        let _timing = crate::notice_cost_timing::span("search.commit");
        generation.commit(tx, index_changed)?;
        #[cfg(any(test, feature = "context-db-timing"))]
        if let Some(clock) = clock {
            clock.stop().save("search/append", rows, text_bytes);
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(hook) = AFTER_BATCH.with_borrow_mut(Option::take) {
            hook();
        }
        if stopped {
            break;
        }
    }
    Ok(WriteOutcome::Written)
}

struct PreparedEntry<'a> {
    entry: &'a Entry,
    content: String,
    split: Option<String>,
}

impl<'a> PreparedEntry<'a> {
    fn new(entry: &'a Entry) -> Self {
        let content = content_of(entry);
        let split = match crate::cjk::cjk_split(&content) {
            Cow::Borrowed(_) => None,
            Cow::Owned(split) => Some(split),
        };
        Self {
            entry,
            content,
            split,
        }
    }

    fn indexed(&self) -> &str {
        self.split.as_deref().unwrap_or(&self.content)
    }
}

/// Prepare a single prefix, keeping any entries left over from a time-limited
/// reconcile transaction in order. Even an oversized first entry makes progress.
fn fill_batch<'a>(
    prepared: &mut VecDeque<PreparedEntry<'a>>,
    pending: &mut std::iter::Peekable<impl Iterator<Item = PreparedEntry<'a>>>,
    row_limit: usize,
    byte_limit: usize,
) -> usize {
    let mut bytes = 0usize;
    let mut count = 0;
    while count < row_limit {
        let Some(next) = prepared.get(count).or_else(|| pending.peek()) else {
            break;
        };
        let next_bytes = bytes.saturating_add(next.indexed().len());
        if count > 0 && next_bytes > byte_limit {
            break;
        }
        if count == prepared.len() {
            prepared.push_back(pending.next().unwrap());
        }
        bytes = next_bytes;
        count += 1;
    }
    count
}

/// The transcript changed from `from_ordinal` on (a revert or a branch
/// switch): forget the index rows from there.
pub fn forget_from(
    conn: &mut Connection,
    harness: &str,
    session: &str,
    from_ordinal: u64,
) -> rusqlite::Result<()> {
    forget_with_generation(
        conn,
        &IndexGeneration::default(),
        harness,
        session,
        from_ordinal,
    )
}

fn forget_with_generation(
    conn: &mut Connection,
    generation: &IndexGeneration,
    harness: &str,
    session: &str,
    from_ordinal: u64,
) -> rusqlite::Result<()> {
    let from_number = from_ordinal as i64;
    let Some(name) = storage_of(conn, harness, session)? else {
        return Ok(());
    };
    let legacy = generation.legacy_rows(conn, name.id())?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match write_name(&tx, harness, session)? {
        Err(hold) => return end_stopped(tx, hold),
        // A move changed where the chat's rows are since they were looked up.
        Ok(now) if now != name => {
            drop(tx);
            return forget_with_generation(conn, generation, harness, session, from_ordinal);
        }
        Ok(_) => (),
    }
    let changed = delete_from(&tx, &name, from_number, &legacy)?;
    if watermark(&tx, session)? >= from_number {
        set_watermark(&tx, harness, session, from_number - 1)?;
    }
    mc_db::search_gaps::truncate(&tx, session, from_ordinal)?;
    generation.commit(tx, changed)
}

pub use crate::context_db::message_index::IndexGeneration;

/// One message hit.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageHit {
    pub number: i64,
    pub message_id: String,
    pub role: String,
    pub content: String,
    pub score: f64,
}

#[derive(Clone, Debug)]
struct Row {
    bm25: f64,
    rowid: i64,
    number: i64,
    message_id: String,
    role: String,
    content: String,
}

/// What a lane searches for.
pub struct Query<'a> {
    pub text: &'a str,
    /// Results to return.
    pub limit: usize,
    /// Literal probes from the query (see [`super::text::literal_probes`]).
    pub probes: &'a [String],
    pub dates: Option<DateRange>,
    /// Message ordinals with at least one original part still in view.
    pub visible: Option<&'a BTreeSet<i64>>,
}

/// An inclusive millisecond range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateRange {
    pub from: i64,
    pub to: i64,
}

impl DateRange {
    pub fn contains(&self, at: i64) -> bool {
        at >= self.from && at <= self.to
    }
}

/// How the message lane reaches one session's rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The session has nothing indexed: no row in `message_fts_rowid_map`
    /// and an index watermark of 0. Its reads would find nothing, so no
    /// full-text read runs.
    Nothing,
    /// Every full-text row of the session has its rowid in the rowid map,
    /// so matches are screened by the session's mapped rowids before any
    /// row's stored content is read.
    Mapped,
    /// As [`Reach::Mapped`], and each row's map entry also carries that row's
    /// own message number. Matches are then ranked from the full-text index
    /// and the map alone, and only the messages a search returns are read from
    /// the store. Without this proof the number has to come from the stored
    /// row, and reading any column of it loads the whole text.
    Paired,
    /// Some full-text rows of the session are missing from the map (rows
    /// written before the map existed), and the coverage proof found every
    /// one of them: these are their rowids, in ascending order. Matches are
    /// screened by the session's mapped rowids and these rowids, the same
    /// way as for [`Reach::Mapped`].
    Partly(Arc<[i64]>),
    /// No proof says which of the session's full-text rows the map lacks:
    /// every match in the store is checked by its session id, which is read
    /// from the row's stored content.
    Unmapped,
}

/// Keeps a match only when the session's rowid map holds its rowid, before
/// the `session_id` column is read: that column is `UNINDEXED`, so reading
/// it loads the whole stored row, and an ORed query matches about half the
/// store. The unary `+` keeps SQLite from running the full-text query again
/// for each mapped rowid. The test of the row's owner after it stays (see
/// [`Matches`]), so a map row naming the wrong session can never let another
/// session's message through. `?1` is the session in every statement that
/// uses it.
const SESSION_SCREEN: &str = "+message_history_fts.rowid IN (
    SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id = ?1) AND";

/// [`SESSION_SCREEN`] for the messages already in the model's view alone:
/// those after `?6` up to `?5`, and those listed at `?7`. It finds them by the
/// numbers in the map, so it needs [`Reach::Paired`].
const LIVE_SCREEN: &str = "+message_history_fts.rowid IN (
    SELECT fts_rowid FROM message_fts_rowid_map
     WHERE session_id = ?1 AND message_ordinal > ?6 AND message_ordinal <= ?5
    UNION ALL SELECT fts_rowid FROM message_fts_rowid_map
     WHERE session_id = ?1 AND message_ordinal IN (SELECT value FROM json_each(?7))) AND";

/// The number of a match, read from its stored row.
const STORED_NUMBER: &str = "CAST(message_history_fts.message_ordinal AS INTEGER)";

/// Finds a match's map entry. The `CROSS JOIN` keeps the matches the outer
/// loop: once `ANALYZE` has recorded that a chat has few messages on average,
/// SQLite would otherwise start from the chat's map entries and run the
/// full-text query again for each of them.
const MAP_JOIN: &str = "CROSS JOIN message_fts_rowid_map AS map
    ON map.session_id = ?1 AND map.fts_rowid = message_history_fts.rowid";

/// How a ranked read learns a match's number and that it is the session's.
struct Matches {
    join: &'static str,
    number: &'static str,
    owned: &'static str,
}

impl Matches {
    fn of(reach: &Reach, dated: bool) -> Self {
        if *reach == Reach::Paired {
            Self {
                join: MAP_JOIN,
                number: "map.message_ordinal",
                // Every row has its own entry in the map, so a rowid with one
                // entry is described by it. An entry can also be stale and
                // name a rowid that another message has now; only then does
                // the stored row have to say whose it is. `CASE` and not
                // `OR`: SQLite would test the stored row first in an `OR`.
                owned: "CASE (SELECT COUNT(*) FROM message_fts_rowid_map AS entry
                               WHERE entry.fts_rowid = message_history_fts.rowid)
                        WHEN 1 THEN 1
                        ELSE message_history_fts.session_id = ?1
                         AND CAST(message_history_fts.message_ordinal AS INTEGER) = map.message_ordinal
                        END",
            }
        } else {
            Self {
                join: if dated { MAP_JOIN } else { "" },
                number: STORED_NUMBER,
                owned: "message_history_fts.session_id = ?1",
            }
        }
    }
}

/// The screen a read of `reach` starts its conditions with: for
/// [`Reach::Partly`], [`SESSION_SCREEN`] widened by the session's rowids
/// the map lacks, bound as a JSON array at `?{slot}` (see
/// [`unmapped_rowids`]). Without the screen, an unscreened read loads the
/// stored row of every match in the store to test its session.
fn screen(reach: &Reach, slot: usize) -> String {
    match reach {
        Reach::Mapped | Reach::Paired => SESSION_SCREEN.to_owned(),
        Reach::Partly(_) => format!(
            "+message_history_fts.rowid IN (
                SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id = ?1
                UNION ALL SELECT value FROM json_each(?{slot})) AND"
        ),
        Reach::Nothing | Reach::Unmapped => String::new(),
    }
}

/// The parameter [`screen`] binds at its slot, when it binds one.
fn unmapped_rowids(reach: &Reach) -> Option<rusqlite::types::Value> {
    match reach {
        Reach::Partly(rowids) => Some(rusqlite::types::Value::Text(
            serde_json::to_string(&rowids[..]).expect("rowids serialize"),
        )),
        _ => None,
    }
}
pub use crate::context_db::message_index::Coverage;

use crate::context_db::message_index::UNMAPPED_LIMIT;

/// How the message lane reaches the rows of the chat stored under `name`. A
/// dated read joins the rowid map anyway, so it only ever finds mapped rows
/// and can always be screened by them, as the plugin does.
pub fn reach(
    conn: &Connection,
    coverage: &mut Coverage,
    name: &StorageName,
    dates: Option<DateRange>,
) -> Reach {
    let mapped = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM message_fts_rowid_map WHERE session_id = ?1)",
        params![name.id()],
        |row| row.get::<_, bool>(0),
    );
    match mapped {
        // Every writer of the index maps each row it adds and raises the
        // session's watermark in the same transaction.
        Ok(false) if watermark(conn, name.chat()).is_ok_and(|mark| mark <= 0) => {
            return Reach::Nothing
        }
        Ok(_) => {}
        Err(_) => return Reach::Unmapped,
    }
    if dates.is_some() && !row_map::stable_pairs(conn, name.id()).unwrap_or(false) {
        return Reach::Mapped;
    }
    screened_reach(conn, coverage, name.id())
}

pub fn screened_reach(conn: &Connection, coverage: &mut Coverage, id: &StorageId) -> Reach {
    if row_map::stable_pairs(conn, id).unwrap_or(false) {
        return Reach::Paired;
    }
    match coverage.unmapped(conn, id) {
        Some(rowids) if rowids.is_empty() => Reach::Mapped,
        Some(rowids) => Reach::Partly(rowids),
        None => Reach::Unmapped,
    }
}

/// The session and filters every full-text read of one search shares.
#[derive(Clone, Copy)]
struct Within<'a> {
    id: &'a StorageId,
    /// The newest message number a read may return.
    cutoff: i64,
    dates: Option<DateRange>,
    visible: Option<&'a BTreeSet<i64>>,
    view: Option<&'a Visibility>,
    reach: &'a Reach,
    /// Set only by the dreamer lab's history search. `None`, which every
    /// other caller passes, adds nothing to the query.
    lab_role: Option<LabRole>,
}

/// Whose messages the dreamer lab's history search reads. It lists what the
/// person wrote and what the agent wrote as separate groups, so the choice is
/// made in the query, before the row limit, and not by dropping rows after.
#[derive(Clone, Copy)]
pub(super) enum LabRole {
    /// Messages the person typed. A user-role message that starts with a
    /// `<system-reminder>` block is a notice the host delivered, not the
    /// person's words, and is left out.
    Person,
    /// The agent's own replies.
    Agent,
}

impl LabRole {
    fn filter(role: Option<Self>) -> &'static str {
        match role {
            Some(Self::Person) => {
                "AND role = 'user' AND instr(content, '<system-reminder>') <> 1
                AND CAST(message_history_fts.message_ordinal AS INTEGER) > 0"
            }
            Some(Self::Agent) => {
                "AND role = 'assistant'
                AND CAST(message_history_fts.message_ordinal AS INTEGER) > 0"
            }
            None => "",
        }
    }
}

impl Within<'_> {
    fn admits(&self, row: &Row) -> bool {
        admits(row, self.cutoff)
    }
}

/// Whether a row a read returned may be shown: its number parsed and is not
/// past the cutoff.
fn admits(row: &Row, cutoff: i64) -> bool {
    row.number >= 0 && row.number <= cutoff
}

/// The cutoff that leaves out the rows the indexer has marked out of date
/// ([`rows_through`]). Lowering the cutoff keeps the statement, and with it
/// the query plan and the number of hits. When the mark can't be read, no row
/// is known to be current.
fn current_rows(through: rusqlite::Result<i64>) -> i64 {
    through.unwrap_or(0)
}

/// Run one sanitized FTS query over the session's indexed messages up to
/// the cutoff, best first, and return the rows of `page` (a limit and an
/// offset) before [`Within::admits`] drops any. The cutoff applies before
/// the limit, so newer matches never crowd out older ones. Ties in rank
/// and message number fall to the rowid, so a shorter page is always the
/// start of a longer one.
///
/// With `counted`, the answer also says how many messages match, whatever the
/// page and including those matched only by an old hint.
fn query_raw(
    conn: &Connection,
    within: Within,
    fts: &str,
    page: (usize, usize),
    counted: bool,
) -> ChatMatches {
    query_raw_after(conn, within, fts, page, None, counted).unwrap_or_default()
}

/// The statement of [`query_raw_after`]. It sorts numbers alone: a common word
/// matches much of a chat, and a sort that carried the texts would copy all of
/// them to show a few.
fn ranked_sql(within: &Within, after: bool) -> String {
    let Matches {
        join,
        number,
        owned,
    } = Matches::of(within.reach, within.dates.is_some());
    let date_filter = match within.dates {
        Some(_) => "AND map.message_time_ms BETWEEN ?4 AND ?5",
        None => "",
    };
    let (after_filter, screen_start) = if after {
        (
            format!(
                "AND (bm25(message_history_fts), {number}, message_history_fts.rowid)
                    > (?7, ?8, ?9)"
            ),
            10,
        )
    } else {
        (String::new(), 7)
    };
    let screen = screen(within.reach, screen_start);
    let role_filter = LabRole::filter(within.lab_role);
    let visible = if within.view.is_some() {
        format!(
            "({number}, CAST(message_history_fts.message_id AS TEXT)) NOT IN
          (SELECT CAST(key AS INTEGER), value FROM json_each(?6))"
        )
    } else {
        format!("{number} NOT IN (SELECT value FROM json_each(?6))")
    };
    format!(
        "SELECT bm25(message_history_fts), {number}, message_history_fts.rowid
           FROM message_history_fts {join}
          WHERE {screen} {owned} AND message_history_fts MATCH ?2
            AND {number} <= ?3 {date_filter}
            AND {visible}
            {after_filter} {role_filter}
          ORDER BY bm25(message_history_fts), {number} ASC, message_history_fts.rowid ASC"
    )
}

fn query_raw_after(
    conn: &Connection,
    within: Within,
    fts: &str,
    page: (usize, usize),
    after: Option<AppPosition>,
    counted: bool,
) -> rusqlite::Result<ChatMatches> {
    if fts.is_empty() || *within.reach == Reach::Nothing {
        return Ok(ChatMatches::default());
    }
    let sql = ranked_sql(&within, after.is_some());
    let read = |conn: &Connection| -> rusqlite::Result<ChatMatches> {
        let mut statement = conn.prepare_cached(&sql)?;
        // The number is tested again: the map's word for it is only as good
        // as the map.
        let mut stored = conn.prepare_cached(
            "SELECT message_ordinal, message_id, role, content FROM message_history_fts
              WHERE rowid = ?1 AND session_id = ?2 AND CAST(message_ordinal AS INTEGER) = ?3",
        )?;
        let visible = match within.view {
            Some(view) => serde_json::to_string(&view.whole),
            None => serde_json::to_string(&within.visible.cloned().unwrap_or_default()),
        }
        .expect("visible messages serialize");
        let mut values: Vec<rusqlite::types::Value> = vec![
            within.id.as_str().to_owned().into(),
            // The table also indexes `role`, so restrict matching to the content.
            format!("content : ({fts})").into(),
            within.cutoff.into(),
            within.dates.map(|dates| dates.from).into(),
            within.dates.map(|dates| dates.to).into(),
            visible.into(),
        ];
        if let Some(after) = after {
            // FTS ranks against the whole corpus, not just this chat. Seek
            // using the anchor's score in the same snapshot as this page.
            let current: Option<f64> = conn
                .prepare_cached(
                    "SELECT bm25(message_history_fts) FROM message_history_fts
                      WHERE rowid = ?1 AND session_id = ?2
                        AND CAST(message_ordinal AS INTEGER) = ?3
                        AND message_history_fts MATCH ?4",
                )?
                .query_row(
                    params![after.rowid, within.id, after.ordinal, &values[1]],
                    |row| row.get(0),
                )
                .optional()?;
            values.extend([
                current.unwrap_or(after.bm25).into(),
                after.ordinal.into(),
                after.rowid.into(),
            ]);
        }
        values.extend(unmapped_rowids(within.reach));
        let mut recheck = None;
        let mut found = ChatMatches::default();
        let mut skip = page.1;
        // Keep the ordered cursor open when a hint was the only match. Starting
        // another ranked query would find and sort the same matches again.
        let mut ranked = statement.query(rusqlite::params_from_iter(values))?;
        while counted || found.rows.len() < page.0 {
            let Some(next) = ranked.next()? else { break };
            found.count += 1;
            let number: i64 = next.get(1)?;
            let partial = within
                .view
                .is_some_and(|view| view.partial.contains_key(&number));
            if found.rows.len() == page.0 && !partial {
                continue;
            }
            let (bm25, rowid): (f64, i64) = (next.get(0)?, next.get(2)?);
            let row = stored
                .query_row(params![rowid, within.id, number], |row| {
                    let number = match row.get::<_, rusqlite::types::Value>(0)? {
                        rusqlite::types::Value::Integer(number) => number,
                        rusqlite::types::Value::Text(text) => text.trim().parse().unwrap_or(-1),
                        _ => -1,
                    };
                    Ok(Row {
                        number,
                        message_id: row.get(1)?,
                        role: row.get(2)?,
                        content: crate::cjk::restore(row.get(3)?),
                        bm25,
                        rowid,
                    })
                })
                .optional()?;
            let Some(mut row) = row else { continue };
            if let Some(hidden) = within
                .view
                .and_then(|view| view.hidden_text(row.number, &row.message_id))
            {
                if !matches_projected_text(&mut recheck, hidden, fts)? {
                    found.count -= 1;
                    continue;
                }
                row.content = hidden.to_owned();
            }
            if found.rows.len() == page.0 {
                continue;
            }
            if row.role == "user" {
                if let Cow::Owned(cleaned) =
                    mc_base::hint_text::without_normalized_hint(&row.content)
                {
                    if !matches_projected_text(&mut recheck, &cleaned, fts)? {
                        continue;
                    }
                    row.content = cleaned;
                }
            }
            if skip > 0 {
                skip -= 1;
            } else {
                found.rows.push(row);
            }
        }
        Ok(found)
    };
    match read(conn) {
        // A query that FTS5 can't take, malformed or too large, finds nothing.
        Err(rusqlite::Error::SqliteFailure(_, Some(why))) if why.starts_with("fts5") => {
            Ok(ChatMatches::default())
        }
        read => read,
    }
}

/// A whole-message match may disappear after removing an old search hint
/// or the parts still in view. Use the same tokenizer and query syntax to
/// test the remaining text, including phrase and stemmed matches.
fn matches_projected_text(
    index: &mut Option<Connection>,
    content: &str,
    fts: &str,
) -> rusqlite::Result<bool> {
    if index.is_none() {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE candidate USING fts5(content, tokenize='porter unicode61')",
        )?;
        *index = Some(conn);
    }
    let conn = index.as_ref().expect("candidate index");
    conn.execute("DELETE FROM candidate", [])?;
    conn.execute(
        "INSERT INTO candidate(content) VALUES (?1)",
        [crate::cjk::cjk_split(content).as_ref()],
    )?;
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM candidate WHERE candidate MATCH ?1)",
        [fts],
        |row| row.get(0),
    )
}

/// The rows a read of at most `fetch` rows keeps, taken from the start of a
/// longer read of the same query.
fn window(raw: &[Row], fetch: usize, cutoff: i64) -> Vec<Row> {
    raw.iter()
        .take(fetch)
        .filter(|row| admits(row, cutoff))
        .cloned()
        .collect()
}

/// Read a window of visible messages and hidden history by offset. The app
/// read uses [`app_page_with_reach`] to continue from a ranked position.
pub fn app_page(
    conn: &Connection,
    id: &StorageId,
    text: &str,
    offset: usize,
    limit: usize,
) -> Vec<MessageHit> {
    app_rows(conn, id, text, offset, None, limit, &Reach::Unmapped)
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(index, row)| hit(row, text, 1.0 / (offset + index + 1) as f64))
        .collect()
}

/// The app's internal sort key; the public hit score is still reciprocal rank.
#[derive(Clone, Copy)]
pub struct AppPosition {
    pub bm25: f64,
    pub ordinal: i64,
    pub rowid: i64,
}

/// A failed read is an error and not an empty page, so that an app doesn't
/// tell the person that nothing was found.
pub fn app_page_with_reach(
    conn: &Connection,
    id: &StorageId,
    text: &str,
    after: Option<AppPosition>,
    seen: usize,
    limit: usize,
    reach: &Reach,
) -> rusqlite::Result<Vec<(MessageHit, AppPosition)>> {
    Ok(app_rows(conn, id, text, 0, after, limit, reach)?
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let position = AppPosition {
                bm25: row.bm25,
                ordinal: row.number,
                rowid: row.rowid,
            };
            (hit(&row, text, 1.0 / (seen + index + 1) as f64), position)
        })
        .collect())
}

fn app_rows(
    conn: &Connection,
    id: &StorageId,
    text: &str,
    offset: usize,
    after: Option<AppPosition>,
    limit: usize,
    reach: &Reach,
) -> rusqlite::Result<Vec<Row>> {
    let within = Within {
        id,
        cutoff: rows_through_id(conn, id)?,
        dates: None,
        visible: None,
        view: None,
        reach,
        lab_role: None,
    };
    let base = sanitize_fts_query(text.trim());
    let read = |fts: &str| -> rusqlite::Result<Vec<_>> {
        let mut rows = query_raw_after(conn, within, fts, (limit, offset), after, false)?.rows;
        rows.retain(|row| within.admits(row));
        Ok(rows)
    };
    let rows = read(&base)?;
    if rows.is_empty()
        && (offset == 0 && after.is_none()
            || query_raw_after(conn, within, &base, (1, 0), None, false)?
                .rows
                .iter()
                .all(|row| !within.admits(row)))
    {
        read(&relaxed_fts_query(text))
    } else {
        Ok(rows)
    }
}

/// The statement of [`count_live_matches`]. A match comes with its text only
/// when it is a person's message with a search hint in it.
fn live_sql(reach: &Reach, dated: bool, view: bool) -> String {
    let screen = if *reach == Reach::Paired {
        LIVE_SCREEN.to_owned()
    } else {
        screen(reach, 8)
    };
    let (join, date_filter) = if dated {
        (MAP_JOIN, "AND map.message_time_ms BETWEEN ?3 AND ?4")
    } else {
        ("", "")
    };
    let visible = if view {
        format!(
            "({STORED_NUMBER}, CAST(message_history_fts.message_id AS TEXT)) IN
          (SELECT CAST(key AS INTEGER), value FROM json_each(?7))"
        )
    } else {
        format!("{STORED_NUMBER} IN (SELECT value FROM json_each(?7))")
    };
    format!(
        "SELECT CASE WHEN message_history_fts.role = 'user'
                      AND instr(message_history_fts.content, '<ctx-search-hint>') > 0
                     THEN message_history_fts.content END
           FROM message_history_fts {join}
          WHERE {screen} message_history_fts.session_id = ?1 AND message_history_fts MATCH ?2
            {date_filter} AND {STORED_NUMBER} <= ?5
            AND ({STORED_NUMBER} > ?6 OR {visible})"
    )
}

/// How many indexed matches are newer than the cutoff or still in view, so a
/// result can say they were left out because the model already sees them.
///
/// Those messages alone are read. A chat's view holds a small part of a long
/// history, while a common word can match much of it.
pub fn count_live_matches(
    conn: &Connection,
    id: &StorageId,
    query: &str,
    cutoff: i64,
    dates: Option<DateRange>,
    visible: Option<&BTreeSet<i64>>,
    reach: &Reach,
) -> u64 {
    let visible = visible.filter(|visible| !visible.is_empty());
    count_live_matches_inner(
        conn,
        id,
        query,
        cutoff,
        dates,
        reach,
        visible.map(|numbers| serde_json::to_string(numbers).expect("ordinals serialize")),
        false,
    )
}

pub(super) fn count_visible_matches(
    conn: &Connection,
    id: &StorageId,
    query: &str,
    dates: Option<DateRange>,
    reach: &Reach,
    view: &Visibility,
) -> u64 {
    let fts = sanitize_fts_query(query.trim());
    if fts.is_empty() || *reach == Reach::Nothing {
        return 0;
    }
    let mut visible = view.whole.clone();
    let mut recheck = None;
    for (number, part) in &view.partial {
        if matches!(
            matches_projected_text(&mut recheck, &part.shown, &fts),
            Ok(true)
        ) && matches!(
            matches_projected_text(&mut recheck, &part.hidden, &fts),
            Ok(false)
        ) {
            visible.insert(*number, part.id.clone());
        }
    }
    count_live_matches_inner(
        conn,
        id,
        query,
        i64::MAX,
        dates,
        reach,
        (!visible.is_empty()).then(|| serde_json::to_string(&visible).expect("messages serialize")),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn count_live_matches_inner(
    conn: &Connection,
    id: &StorageId,
    query: &str,
    cutoff: i64,
    dates: Option<DateRange>,
    reach: &Reach,
    visible: Option<String>,
    view: bool,
) -> u64 {
    let fts = sanitize_fts_query(query.trim());
    let through = current_rows(rows_through_id(conn, id));
    if fts.is_empty() || *reach == Reach::Nothing || (cutoff >= through && visible.is_none()) {
        return 0;
    }
    let count = || -> rusqlite::Result<u64> {
        let mut statement = conn.prepare_cached(&live_sql(reach, dates.is_some(), view))?;
        let mut values: Vec<rusqlite::types::Value> = vec![
            id.as_str().to_owned().into(),
            format!("content : ({fts})").into(),
            dates.map(|dates| dates.from).into(),
            dates.map(|dates| dates.to).into(),
            through.into(),
            cutoff.into(),
            visible.unwrap_or_else(|| "[]".into()).into(),
        ];
        values.extend(unmapped_rowids(reach));
        let mut recheck = None;
        let mut count = 0;
        for content in statement.query_map(rusqlite::params_from_iter(values), |row| {
            row.get::<_, Option<String>>(0)
        })? {
            if let Some(content) = content? {
                let content = crate::cjk::original(&content);
                if let Cow::Owned(cleaned) = mc_base::hint_text::without_normalized_hint(&content) {
                    if !matches_projected_text(&mut recheck, &cleaned, &fts)? {
                        continue;
                    }
                }
            }
            count += 1;
        }
        Ok(count)
    };
    count().unwrap_or_default()
}

fn linear_decay(rank: usize, total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (1.0 - rank as f64 / total as f64).max(0.0)
}

fn hit(row: &Row, query: &str, score: f64) -> MessageHit {
    MessageHit {
        number: row.number,
        message_id: row.message_id.clone(),
        role: row.role.clone(),
        content: excerpt_of(&row.content, query),
        score,
    }
}

/// The part of a message a hit shows.
pub(super) fn excerpt_of(content: &str, query: &str) -> String {
    excerpt::labeled_excerpt(content, query).unwrap_or_else(|| {
        let snippet = matched_snippet(content, query, super::text::PREVIEW_LIMIT);
        if snippet.is_empty() {
            preview(content)
        } else {
            snippet
        }
    })
}

/// Search the messages of the chat stored under `name`, up to message
/// `cutoff`. With no probes, the ANDed query ranks alone (falling back to its ORed form when
/// `relaxed` and it found nothing); with probes, the query and each probe
/// rank separately and fuse, each probe weighted by how rare it is.
pub fn search(
    conn: &Connection,
    name: &StorageName,
    wanted: &Query,
    cutoff: i64,
    relaxed: bool,
    reach: &Reach,
) -> Vec<MessageHit> {
    search_at(conn, name, wanted, &[wanted.limit], cutoff, relaxed, reach)
        .pop()
        .unwrap_or_default()
}

/// [`search`] at several depths from one set of reads: for each of
/// `limits`, in order, the hits [`search`] returns with `wanted.limit` set
/// to it. Each query is read once, deep enough for the largest limit, and
/// each depth uses only the rows a read of its own size returns, so every
/// list equals a separate search at that limit.
pub fn search_at(
    conn: &Connection,
    name: &StorageName,
    wanted: &Query,
    limits: &[usize],
    cutoff: i64,
    relaxed: bool,
    reach: &Reach,
) -> Vec<Vec<MessageHit>> {
    search_at_with_role(conn, name, wanted, limits, cutoff, relaxed, reach, None)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_at_with_role(
    conn: &Connection,
    name: &StorageName,
    wanted: &Query,
    limits: &[usize],
    cutoff: i64,
    relaxed: bool,
    reach: &Reach,
    lab_role: Option<LabRole>,
) -> Vec<Vec<MessageHit>> {
    search_with_visibility(
        conn, name, wanted, limits, cutoff, relaxed, reach, lab_role, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_with_visibility(
    conn: &Connection,
    name: &StorageName,
    wanted: &Query,
    limits: &[usize],
    cutoff: i64,
    relaxed: bool,
    reach: &Reach,
    lab_role: Option<LabRole>,
    view: Option<&Visibility>,
) -> Vec<Vec<MessageHit>> {
    search_ranked(
        conn, name, wanted, limits, cutoff, relaxed, reach, lab_role, view,
    )
    .into_iter()
    .map(|ranked| {
        ranked
            .into_iter()
            .map(|row| row.into_hit(wanted.text))
            .collect()
    })
    .collect()
}

#[allow(clippy::too_many_arguments)]
fn search_ranked(
    conn: &Connection,
    name: &StorageName,
    wanted: &Query,
    limits: &[usize],
    cutoff: i64,
    relaxed: bool,
    reach: &Reach,
    lab_role: Option<LabRole>,
    view: Option<&Visibility>,
) -> Vec<Vec<RankedMessage>> {
    if *reach == Reach::Nothing {
        return limits.iter().map(|_| Vec::new()).collect();
    }
    let within = Within {
        id: name.id(),
        cutoff: cutoff.min(current_rows(rows_through(conn, name))),
        dates: wanted.dates,
        visible: wanted.visible,
        view,
        reach,
        lab_role,
    };
    let deepest = limits.iter().copied().map(rows_read).max().unwrap_or(0);
    rank_at(
        wanted,
        limits,
        within.cutoff,
        relaxed,
        || indexed_corpus(conn, name.chat(), within.cutoff),
        |fts, counted| query_raw(conn, within, fts, (deepest, 0), counted),
    )
}

/// What a history search ranks of one chat whose rows `reach` says how to
/// find.
pub(super) fn rank_chat(
    conn: &Connection,
    name: &StorageName,
    wanted: &Query,
    reach: &Reach,
    role: LabRole,
) -> Vec<RankedMessage> {
    search_ranked(
        conn,
        name,
        wanted,
        &[wanted.limit],
        i64::MAX,
        true,
        reach,
        Some(role),
        None,
    )
    .pop()
    .unwrap_or_default()
}

/// A search at `limit` reads up to three times that many rows per query.
fn rows_read(limit: usize) -> usize {
    limit * 3
}

/// A ranked message whose excerpt has not been cut yet. Cutting one costs
/// more than ranking it, so a search over many chats does it only for the
/// messages it keeps of all of them.
pub(super) struct RankedMessage {
    row: Row,
    score: f64,
}

impl RankedMessage {
    /// The hit with the message's whole text, for [`excerpt_of`] to cut.
    pub(super) fn into_uncut_hit(self) -> MessageHit {
        MessageHit {
            number: self.row.number,
            message_id: self.row.message_id,
            role: self.row.role,
            content: self.row.content,
            score: self.score,
        }
    }

    fn into_hit(self, query: &str) -> MessageHit {
        let mut hit = self.into_uncut_hit();
        hit.content = excerpt_of(&hit.content, query);
        hit
    }
}

/// The ranking of [`search_at`], over what `read` returns for a full-text
/// query: the best rows and, only when its second argument asks for it, how
/// many messages match, which weighs a probe.
fn rank_at(
    wanted: &Query,
    limits: &[usize],
    cutoff: i64,
    relaxed: bool,
    indexed: impl FnOnce() -> i64,
    mut read: impl FnMut(&str, bool) -> ChatMatches,
) -> Vec<Vec<RankedMessage>> {
    let Query {
        text: query,
        probes,
        ..
    } = *wanted;
    let base = sanitize_fts_query(query.trim());
    if probes.is_empty() {
        let strict = read(&base, false).rows;
        let mut loose: Option<Vec<Row>> = None;
        return limits
            .iter()
            .map(|&limit| {
                let mut rows = window(&strict, rows_read(limit), cutoff);
                if rows.is_empty() && relaxed {
                    let loose =
                        loose.get_or_insert_with(|| read(&relaxed_fts_query(query), false).rows);
                    rows = window(loose, rows_read(limit), cutoff);
                }
                rows.truncate(limit);
                let total = rows.len();
                rows.into_iter()
                    .enumerate()
                    .map(|(rank, row)| RankedMessage {
                        row,
                        score: linear_decay(rank, total),
                    })
                    .collect()
            })
            .collect();
    }
    let corpus = indexed().min(cutoff.max(0)) as f64;
    let mut lists: Vec<(Vec<Row>, f64)> = Vec::new();
    if !base.is_empty() {
        lists.push((read(&base, false).rows, 1.0));
    }
    let mut weights: HashMap<&str, f64> = HashMap::new();
    for probe in probes {
        let fts = sanitize_fts_query(probe);
        if fts.is_empty() {
            continue;
        }
        let found = read(&fts, true);
        let df = found.count as f64;
        let weight = if corpus <= 0.0 || df <= 0.0 {
            1.0
        } else {
            1.0 / (1.0 + IDF_FALLOFF * df / corpus)
        };
        weights.insert(probe.as_str(), weight);
        lists.push((found.rows, weight));
    }
    limits
        .iter()
        .map(|&limit| {
            let mut fused: Vec<(Row, f64)> = Vec::new();
            for (raw, weight) in &lists {
                for (rank, row) in window(raw, rows_read(limit), cutoff).iter().enumerate() {
                    let contribution = weight / (RRF_K + rank as f64);
                    match fused
                        .iter_mut()
                        .find(|(existing, _)| existing.message_id == row.message_id)
                    {
                        Some((_, score)) => *score += contribution,
                        None => fused.push((row.clone(), contribution)),
                    }
                }
            }
            for (row, score) in &mut fused {
                let best = probes
                    .iter()
                    .filter(|probe| {
                        contains_probe_verbatim(&row.content, std::slice::from_ref(probe))
                    })
                    .map(|probe| weights.get(probe.as_str()).copied().unwrap_or(0.0))
                    .fold(0.0, f64::max);
                if best > 0.0 {
                    *score += best * VERBATIM_RANK_BONUS;
                }
            }
            fused.sort_by(|(left, left_score), (right, right_score)| {
                right_score
                    .partial_cmp(left_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(left.number.cmp(&right.number))
            });
            fused.truncate(limit);
            let total = fused.len();
            fused
                .into_iter()
                .enumerate()
                .map(|(rank, (row, _))| RankedMessage {
                    row,
                    score: linear_decay(rank, total),
                })
                .collect()
        })
        .collect()
}

/// For each chat of `names`, what [`rank_chat`] ranks with [`Reach::Mapped`]. Each full-text query runs
/// once over all the chats and its rows are dealt out to them. A query per
/// chat walks every match of the store again for every chat, which with a few
/// hundred chats is most of a search's time.
pub(super) fn rank_each_chat(
    conn: &Connection,
    names: &[&StorageName],
    wanted: &Query,
    role: LabRole,
) -> Vec<Vec<RankedMessage>> {
    let cutoffs: Vec<_> = names
        .iter()
        .map(|name| current_rows(rows_through(conn, name)))
        .collect();
    let chats: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.session(), index))
        .collect();
    // Every chat asks for the same few full-text queries: the search text and
    // each literal in it, such as a file name, that is also searched alone.
    let dealt = RefCell::new(HashMap::<String, Vec<ChatMatches>>::new());
    let of = |fts: &str, index: usize| {
        Ref::map(
            {
                if !dealt.borrow().contains_key(fts) {
                    let matches = deal_matches(conn, &chats, &cutoffs, wanted, role, fts)
                        // Malformed FTS syntax that survived quoting finds nothing.
                        .unwrap_or_else(|_| names.iter().map(|_| Default::default()).collect());
                    dealt.borrow_mut().insert(fts.to_owned(), matches);
                }
                dealt.borrow()
            },
            |dealt| &dealt[fts][index],
        )
    };
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            rank_at(
                wanted,
                &[wanted.limit],
                cutoffs[index],
                true,
                || indexed_corpus(conn, name.chat(), cutoffs[index]),
                |fts, _| of(fts, index).clone(),
            )
            .pop()
            .unwrap_or_default()
        })
        .collect()
}

/// One chat's share of a full-text query: how many of its messages match, and
/// the best of them.
#[derive(Clone, Default)]
struct ChatMatches {
    count: u64,
    rows: Vec<Row>,
}

/// Run one full-text query over all of `chats`, with the conditions and the
/// order of [`query_raw`].
fn deal_matches(
    conn: &Connection,
    chats: &HashMap<&str, usize>,
    cutoffs: &[i64],
    wanted: &Query,
    role: LabRole,
    fts: &str,
) -> rusqlite::Result<Vec<ChatMatches>> {
    let mut dealt: Vec<ChatMatches> = cutoffs.iter().map(|_| ChatMatches::default()).collect();
    if fts.is_empty() {
        return Ok(dealt);
    }
    // The dates narrow the list of rows a match must be in. Joining the matches
    // to the rowid map instead would look up every one of them there, which
    // takes seconds for a common word.
    let dates = match wanted.dates {
        Some(_) => "AND message_time_ms BETWEEN ?3 AND ?4",
        None => "AND ?3 IS NULL AND ?4 IS NULL",
    };
    let role_filter = LabRole::filter(Some(role));
    // A common word matches much of the store, so the sort carries no text.
    let mut statement = conn.prepare_cached(&format!(
        "SELECT message_history_fts.session_id, CAST(message_history_fts.message_ordinal AS INTEGER),
                message_history_fts.message_id, message_history_fts.role,
                bm25(message_history_fts), message_history_fts.rowid
           FROM message_history_fts
          WHERE +message_history_fts.rowid IN (SELECT fts_rowid FROM message_fts_rowid_map
                   WHERE session_id IN (SELECT value FROM json_each(?1)) {dates})
            AND message_history_fts MATCH ?2 {role_filter}
          ORDER BY bm25(message_history_fts), CAST(message_history_fts.message_ordinal AS INTEGER) ASC,
                   message_history_fts.rowid ASC"
    ))?;
    let mut content =
        conn.prepare_cached("SELECT content FROM message_history_fts WHERE rowid = ?1")?;
    let sessions =
        serde_json::to_string(&chats.keys().collect::<Vec<_>>()).expect("session ids serialize");
    // The table also indexes `role`, so restrict matching to the content.
    let mut found = statement.query(params![
        sessions,
        format!("content : ({fts})"),
        wanted.dates.map(|dates| dates.from),
        wanted.dates.map(|dates| dates.to),
    ])?;
    let deepest = rows_read(wanted.limit);
    let mut recheck = None;
    while let Some(found) = found.next()? {
        let number: i64 = found.get(1)?;
        let Some(&chat) = found
            .get_ref(0)?
            .as_str()
            .ok()
            .and_then(|session| chats.get(session))
            .filter(|&&chat| number <= cutoffs[chat])
        else {
            continue;
        };
        let matches = &mut dealt[chat];
        matches.count += 1;
        if matches.rows.len() == deepest {
            continue;
        }
        let rowid: i64 = found.get(5)?;
        let text: String = content.query_row([rowid], |row| row.get(0))?;
        let role: String = found.get(3)?;
        let mut text = crate::cjk::restore(text);
        if role == "user" {
            if let Cow::Owned(cleaned) = mc_base::hint_text::without_normalized_hint(&text) {
                if !matches_projected_text(&mut recheck, &cleaned, fts)? {
                    continue;
                }
                text = cleaned;
            }
        }
        matches.rows.push(Row {
            bm25: found.get(4)?,
            rowid,
            number,
            message_id: found.get(2)?,
            role,
            content: text,
        });
    }
    Ok(dealt)
}
