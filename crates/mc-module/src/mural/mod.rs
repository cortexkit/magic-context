//! The memory mural: an image of the project memories the history head
//! leaves out of its text, as the plugin's `mural/` builds it. Each memory
//! shows as its compressed cue (a few tokens written by a background model
//! task and stored on the memory row), under category banners.
//!
//! Which memories, in what order (`resolve-mural.ts`):
//! - the project's own memories the head's selection
//!   ([`crate::head_memories`]) left out, so the mural shows exactly what the
//!   text blocks could not;
//! - only those whose stored cue was written from the memory's current text
//!   (the cue's hash equals the SHA-256 of the content); a memory edited since
//!   waits for a new cue;
//! - ordered by category, then importance (highest first), then id, so a new
//!   memory never reshuffles the others in its band. The categories come in
//!   the order of the session's memory profile, each under the banner colour
//!   the profile gives it; a tag without a colour comes after them, by name,
//!   under one neutral colour ([`Categories::banner_order`]).
//!
//! For a coding session this is the plugin's order, except among the older
//! tag names, which the plugin kept in a fixed order of its own and which
//! now come by name.
//!
//! A mural is drawn only when enough of the project's memories have current
//! cues: at least 15, or at least half of them (`muralCoverageGate`). Only a
//! cue the mural's font can draw counts, and only such cues are drawn
//! ([`render::drawable_cue`]): a cue in a script the font lacks, such as
//! Chinese, is left out, and the mural with it when no cue is left.
//!
//! The rendered PNG is stored per project in `mural_manifest`, keyed by the
//! layout text's checksum, which the plugin uses too: when the layout is
//! unchanged, the stored image is used as it is, whichever side drew it, so
//! both serve the same bytes for the same mural. A mural whose banners take
//! colours other than the coding pack's is keyed by its colours as well
//! ([`stored_key`]).

pub mod font;
pub mod render;

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::context_db::StoredMemory;
use crate::memory_categories::Categories;
pub use render::Entry;

/// The fewest current cues that make a mural worth drawing, or the share of
/// the project's memories (`MIN_MURAL_CUED_MEMORIES`, `MIN_MURAL_COVERAGE`).
const MIN_CUED: usize = 15;
const MIN_COVERAGE: f64 = 0.5;
/// What `mural_manifest.model` records for a render no model made.
const DETERMINISTIC_MODEL: &str = "deterministic";

/// The text the history head shows before the mural image
/// (`MEMORY_MURAL_BLOCK`).
pub const BLOCK: &str = "<memory-mural>\nThe project memory mural image follows.\nThe memory mural image lists project memories that did not fit `<project-memory>`, as compressed cues under category banners. A red cue is a prohibition (`⊘thing (reason)`), `→` means leads to. Run `ctx_search` with a cue's identifiers to recall the full memory.\n</memory-mural>";

/// A memory's stored cue and the hash of the text it was written from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cue {
    pub text: Option<String>,
    pub hash: Option<String>,
}

/// A drawn mural.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mural {
    pub png: Vec<u8>,
    /// SHA-256 of the layout text: the mural's identity.
    pub content_hash: String,
    pub width: usize,
    pub height: usize,
    /// The memories it shows.
    pub memory_ids: Vec<i64>,
}

/// The hash a cue must carry to count as current for `content`
/// (`computeCueContentHash`: SHA-256 of the raw text, so any edit counts).
pub fn content_hash(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

fn current(cue: Option<&Cue>, content: &str) -> bool {
    matches!(cue, Some(Cue { text: Some(_), hash: Some(hash) }) if *hash == content_hash(content))
}

/// Whether enough of `memories` have current, non-blank cues the font can
/// draw ([`render::drawable_cue`]). A cue the font can't draw is not on the
/// mural, so it doesn't count towards one.
pub fn coverage_ok(memories: &[StoredMemory], cues: &HashMap<i64, Cue>) -> bool {
    let cued = memories
        .iter()
        .filter(|memory| {
            let cue = cues.get(&memory.id);
            current(cue, &memory.content)
                && cue.and_then(|cue| cue.text.as_deref()).is_some_and(|text| {
                    !text.trim().is_empty() && render::drawable_cue(text).is_some()
                })
        })
        .count();
    !memories.is_empty()
        && (cued >= MIN_CUED || cued as f64 >= MIN_COVERAGE * memories.len() as f64)
}

/// The mural's entries: the memories the head's text left out for room
/// (`left_out`), with current cues, in mural order for the session's
/// `categories`.
pub fn entries(
    memories: &[StoredMemory],
    cues: &HashMap<i64, Cue>,
    left_out: &HashSet<i64>,
    categories: &Categories,
) -> Vec<Entry> {
    ordered_entries(memories, cues, Some(left_out), categories)
}

fn ordered_entries(
    memories: &[StoredMemory],
    cues: &HashMap<i64, Cue>,
    left_out: Option<&HashSet<i64>>,
    categories: &Categories,
) -> Vec<Entry> {
    let mut entries: Vec<Entry> = memories
        .iter()
        .filter(|memory| left_out.is_none_or(|ids| ids.contains(&memory.id)))
        .filter_map(|memory| {
            let cue = cues.get(&memory.id);
            if !current(cue, &memory.content) {
                return None;
            }
            Some(Entry {
                id: memory.id,
                category: memory.category.clone(),
                importance: memory.importance.unwrap_or(50),
                cue: cue?.text.clone()?,
            })
        })
        .collect();
    entries.sort_by(|left, right| {
        categories
            .banner_order(&left.category, &right.category)
            .then(right.importance.cmp(&left.importance))
            .then(left.id.cmp(&right.id))
    });
    entries
}

/// The stored cues of `ids`.
pub fn read_cues(conn: &Connection, ids: &[i64]) -> rusqlite::Result<HashMap<i64, Cue>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let list = serde_json::to_string(ids).expect("ids serialize");
    let mut statement = conn.prepare_cached(
        "SELECT id, mural_cue, mural_cue_hash FROM memories WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = statement.query_map(params![list], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            Cue {
                text: row.get(1)?,
                hash: row.get(2)?,
            },
        ))
    })?;
    rows.collect()
}

/// Prepare the current cues in mural order, if there are enough. A fold
/// only needs the entries it left out. A fit read keeps them for any limit.
pub(crate) fn covered_entries(
    memories: &[StoredMemory],
    cues: &HashMap<i64, Cue>,
    left_out: Option<&HashSet<i64>>,
    categories: &Categories,
) -> Vec<Entry> {
    if coverage_ok(memories, cues) {
        match left_out {
            Some(left_out) => entries(memories, cues, left_out, categories),
            None => ordered_entries(memories, cues, None, categories),
        }
    } else {
        Vec::new()
    }
}

/// The layout can omit entries whose cues the font cannot draw.
pub(crate) fn plan_entries(entries: &[Entry]) -> Option<render::Plan> {
    if entries.is_empty() {
        return None;
    }
    let plan = render::plan(entries);
    (!plan.rendered_ids.is_empty()).then_some(plan)
}

/// The project's mural for `memories` (the project's own rows the head
/// chose from) and the ones its text left out for room, or `None` when
/// there is nothing to draw or too few cues: the font drawing none of the
/// left-out memories' cues is nothing to draw. An unchanged layout reuses
/// the stored image; a new one is drawn and stored. `categories` are the
/// session's, which order the banners and colour them.
pub fn ensure(
    conn: &Connection,
    project: &str,
    memories: &[StoredMemory],
    left_out: &HashSet<i64>,
    categories: &Categories,
    now_ms: i64,
) -> rusqlite::Result<Option<Mural>> {
    let ids: Vec<i64> = memories.iter().map(|memory| memory.id).collect();
    let cues = read_cues(conn, &ids)?;
    let entries = covered_entries(memories, &cues, Some(left_out), categories);
    let Some(plan) = plan_entries(&entries) else {
        return Ok(None);
    };
    let hash = content_hash(&plan.text);
    let key = stored_key(&plan, categories, &hash);
    let stored: Option<(Vec<u8>, String, i64, i64)> = conn
        .query_row(
            "SELECT image, content_hash, width, height FROM mural_manifest WHERE project_path = ?1",
            params![project],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if let Some((png, stored_key, width, height)) = stored {
        if stored_key == key && width as usize == plan.width && height as usize == plan.height {
            return Ok(Some(Mural {
                png,
                content_hash: hash,
                width: plan.width,
                height: plan.height,
                memory_ids: plan.rendered_ids,
            }));
        }
    }
    let png = render::encode_png(&render::raster(&plan, categories), plan.width, plan.height);
    conn.execute(
        "INSERT INTO mural_manifest (project_path, image, content_hash, rendered_at, model, memory_ids_json, width, height)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(project_path) DO UPDATE SET
             image = excluded.image, content_hash = excluded.content_hash,
             rendered_at = excluded.rendered_at, model = excluded.model,
             memory_ids_json = excluded.memory_ids_json,
             width = excluded.width, height = excluded.height",
        params![
            project,
            png,
            key,
            now_ms,
            DETERMINISTIC_MODEL,
            serde_json::to_string(&plan.rendered_ids).expect("ids serialize"),
            plan.width as i64,
            plan.height as i64
        ],
    )?;
    Ok(Some(Mural {
        png,
        content_hash: hash,
        width: plan.width,
        height: plan.height,
        memory_ids: plan.rendered_ids,
    }))
}

/// The key the project's drawn image is stored under in `mural_manifest`.
/// The plugin draws every banner in the coding pack's colours and keys its
/// image by the layout text's checksum alone, so a mural whose drawn banners
/// all have those colours keeps that key, and either side reuses the other's
/// image. When any drawn banner has another colour (another pack's, or a
/// pack whose colours changed), the colours join the key: an image drawn
/// with other colours is never served for this one. The key is only read on
/// a fold that is already drawing the mural; the mural's identity in the
/// head stays the layout's checksum.
fn stored_key(plan: &render::Plan, categories: &Categories, layout: &str) -> String {
    let drawn = render::banner_colours(plan, categories);
    if drawn == render::banner_colours(plan, Categories::bundled()) {
        return layout.to_owned();
    }
    let colours: Vec<String> = drawn
        .iter()
        .map(|(tag, [r, g, b])| format!("{tag}={r},{g},{b}"))
        .collect();
    content_hash(&format!("{}\n{}", plan.text, colours.join(";")))
}

#[cfg(test)]
mod drawable_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_db::ContextDb;

    fn memory(id: i64, category: &str, importance: i32, content: &str) -> StoredMemory {
        StoredMemory {
            id,
            project_path: "pj-mural".into(),
            category: category.into(),
            content: content.into(),
            importance: Some(importance),
            status: "active".into(),
            ..StoredMemory::default()
        }
    }

    fn cued(memory: &StoredMemory, cue: &str) -> (i64, Cue) {
        (
            memory.id,
            Cue {
                text: Some(cue.into()),
                hash: Some(content_hash(&memory.content)),
            },
        )
    }

    #[test]
    fn the_mural_shows_what_the_head_left_out_with_current_cues_in_band_order() {
        let long = "x ".repeat(400);
        let memories = vec![
            memory(1, "NAMING", 90, "kept: the most important"),
            memory(2, "ARCHITECTURE", 10, &format!("left out {long}")),
            memory(3, "PROJECT_RULES", 20, &format!("left out too {long}")),
            memory(
                4,
                "PROJECT_RULES",
                30,
                &format!("edited since its cue {long}"),
            ),
            memory(5, "PROJECT_RULES", 20, &format!("no cue yet {long}")),
        ];
        let mut cues: HashMap<i64, Cue> = [
            cued(&memories[0], "kept"),
            cued(&memories[1], "arch cue"),
            cued(&memories[2], "rule cue"),
        ]
        .into_iter()
        .collect();
        cues.insert(
            4,
            Cue {
                text: Some("stale".into()),
                hash: Some(content_hash("the old text")),
            },
        );
        // The head shows only the first memory and leaves the rest out.
        let entries = entries(
            &memories,
            &cues,
            &HashSet::from([2, 3, 4, 5]),
            Categories::bundled(),
        );
        let shown: Vec<(i64, &str)> = entries
            .iter()
            .map(|entry| (entry.id, entry.cue.as_str()))
            .collect();
        assert_eq!(shown, [(3, "rule cue"), (2, "arch cue")]);
    }

    /// The banners come in the session profile's order, under its colours.
    /// A tag the profile gives no colour (here an older name) comes after
    /// them, by name rather than by importance, under the neutral colour.
    #[test]
    fn banners_take_the_profiles_order_and_colours() {
        let mut profile = crate::memory_profile::bundled_swe().unwrap();
        for category in profile.body["categories"].as_array_mut().unwrap() {
            if category["stream"] == "fact" {
                let order = category["render_order"].as_i64().unwrap();
                category["render_order"] = (10 - order).into();
                category["mural_rgb"] = serde_json::json!([200 + order, 10, 20]);
            }
        }
        let categories = Categories::of_profile(&profile);
        let memories = vec![
            memory(1, "PROJECT_RULES", 50, "a rule"),
            memory(2, "WORKFLOW_RULES", 90, "an older workflow rule"),
            memory(3, "NAMING", 50, "a name"),
            memory(4, "KNOWN_ISSUES", 10, "an older issue"),
        ];
        let cues: HashMap<i64, Cue> = memories
            .iter()
            .map(|memory| cued(memory, &format!("cue {}", memory.id)))
            .collect();
        let all: HashSet<i64> = memories.iter().map(|memory| memory.id).collect();
        let ids = |categories: &Categories| -> Vec<i64> {
            entries(&memories, &cues, &all, categories)
                .iter()
                .map(|entry| entry.id)
                .collect()
        };
        assert_eq!(ids(&categories), [3, 1, 4, 2]);
        assert_eq!(ids(Categories::bundled()), [1, 3, 4, 2]);

        let plan = render::plan(&entries(&memories, &cues, &all, &categories));
        assert_eq!(plan.rendered_ids, [3, 1, 4, 2]);
        let pixels = render::raster(&plan, &categories);
        let drawn = |rgb: [u8; 3]| pixels.chunks(3).any(|pixel| pixel == rgb);
        let profile_colour = |tag: &str| categories.colour(tag).unwrap();
        assert_eq!(profile_colour("NAMING"), [204, 10, 20]);
        assert!(drawn(profile_colour("NAMING")));
        assert!(drawn(profile_colour("PROJECT_RULES")));
        assert!(!drawn(
            Categories::bundled().colour("PROJECT_RULES").unwrap()
        ));
        // The neutral banner of the older names.
        assert!(drawn([72, 78, 86]));
    }

    #[test]
    fn a_mural_needs_fifteen_cues_or_half_the_memories() {
        let memories: Vec<StoredMemory> = (1..=40)
            .map(|id| memory(id, "NAMING", 50, &format!("memory {id}")))
            .collect();
        let cues_for = |count: usize| -> HashMap<i64, Cue> {
            memories
                .iter()
                .take(count)
                .map(|memory| cued(memory, "cue"))
                .collect()
        };
        assert!(!coverage_ok(&memories, &cues_for(14)));
        assert!(coverage_ok(&memories, &cues_for(15)));
        let few = &memories[..10];
        assert!(!coverage_ok(few, &cues_for(4)));
        assert!(coverage_ok(few, &cues_for(5)));
        assert!(!coverage_ok(&[], &HashMap::new()));
    }

    #[test]
    fn an_unchanged_mural_reuses_the_stored_image_and_a_changed_one_is_redrawn() {
        let dir = std::env::temp_dir().join(format!("ck-mc-mural-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = ContextDb::create_for_tests(&dir.join("context.db")).unwrap();
        let long = "y ".repeat(300);
        let mut memories = Vec::new();
        for id in 1..=20 {
            let content = format!("memory {id} {long}");
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash, status, importance,
                     first_seen_at, created_at, updated_at, last_seen_at, mural_cue, mural_cue_hash)
                     VALUES (?1, 'project', 'pj-mural', 'swe:naming', 'NAMING', ?2, ?3, 'active', 50, 1, 1, 1, 1, ?4, ?5)",
                    params![id, content, format!("h{id}"), format!("cue {id}"), content_hash(&content)],
                )
                .unwrap()
            });
            memories.push(memory(id, "NAMING", 50, &content));
        }
        // The head shows the first memory and leaves the rest to the mural.
        let left_out: HashSet<i64> = memories
            .iter()
            .map(|memory| memory.id)
            .filter(|id| *id != 1)
            .collect();
        let first = db
            .with_connection(|conn| {
                ensure(
                    conn,
                    "pj-mural",
                    &memories,
                    &left_out,
                    Categories::bundled(),
                    1,
                )
            })
            .unwrap()
            .expect("a mural");
        // The plugin's stored image for the same layout is served as it is.
        let marker = vec![1u8, 2, 3];
        db.with_connection(|conn| {
            conn.execute("UPDATE mural_manifest SET image = ?1", params![marker])
                .unwrap()
        });
        let again = db
            .with_connection(|conn| {
                ensure(
                    conn,
                    "pj-mural",
                    &memories,
                    &left_out,
                    Categories::bundled(),
                    2,
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(again.png, marker);
        assert_eq!(again.content_hash, first.content_hash);
        // A changed cue changes the layout: drawn and stored again.
        db.with_connection(|conn| {
            conn.execute(
                "UPDATE memories SET mural_cue = 'a new cue' WHERE id = 20",
                [],
            )
            .unwrap()
        });
        let redrawn = db
            .with_connection(|conn| {
                ensure(
                    conn,
                    "pj-mural",
                    &memories,
                    &left_out,
                    Categories::bundled(),
                    3,
                )
            })
            .unwrap()
            .unwrap();
        assert_ne!(redrawn.content_hash, first.content_hash);
        assert_eq!(&redrawn.png[1..4], b"PNG");
        let stored: Vec<u8> = db.with_connection(|conn| {
            conn.query_row("SELECT image FROM mural_manifest", [], |row| row.get(0))
                .unwrap()
        });
        assert_eq!(stored, redrawn.png);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each tag a coding project's profile doesn't declare, nor knows as an
    /// older name, is one group of its own, by name, after the declared
    /// ones; within it memories go by importance. Rows of one such tag are
    /// never split by the importance of another's.
    #[test]
    fn tags_the_profile_does_not_know_are_grouped_by_name_after_its_own() {
        let memories = vec![
            memory(1, "NAMING", 50, "a name"),
            memory(2, "TEST_COVERAGE", 90, "a covered parser"),
            memory(3, "DEBT", 50, "an old shim"),
            memory(4, "TEST_COVERAGE", 10, "a covered lexer"),
        ];
        let cues: HashMap<i64, Cue> = memories
            .iter()
            .map(|memory| cued(memory, &format!("cue {}", memory.id)))
            .collect();
        let all: HashSet<i64> = memories.iter().map(|memory| memory.id).collect();
        let ids: Vec<i64> = entries(&memories, &cues, &all, Categories::bundled())
            .iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(ids, [1, 3, 2, 4]);
    }

    /// One `PEOPLE` memory left out of the head's text, with a current cue,
    /// in a fresh store.
    fn one_person() -> (rusqlite::Connection, StoredMemory, HashSet<i64>) {
        let conn = ContextDb::fresh_in_memory();
        let person = StoredMemory {
            id: 1,
            project_path: "p".into(),
            category: "PEOPLE".into(),
            content: "Dana keeps the ledger.".into(),
            ..StoredMemory::default()
        };
        conn.execute(
            "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                  first_seen_at, created_at, updated_at, last_seen_at, mural_cue, mural_cue_hash)
             VALUES (1, 'project', 'p', 'test.desk:people', 'PEOPLE', ?1, 'h', 1, 1, 1, 1, 'ledger', ?2)",
            params![person.content, content_hash(&person.content)],
        )
        .unwrap();
        (conn, person, HashSet::from([1]))
    }

    /// The desk profile with its `PEOPLE` banner in another colour.
    fn recoloured_desk() -> Categories {
        let mut profile = crate::memory_profile::desk_tests::desk();
        for category in profile.body["categories"].as_array_mut().unwrap() {
            if category["tag"] == "PEOPLE" {
                category["mural_rgb"] = serde_json::json!([31, 55, 75]);
            }
        }
        Categories::of_profile(&profile)
    }

    /// The same layout drawn with other banner colours is another image: the
    /// stored one is not served for it, and what is drawn instead is what a
    /// clean draw gives.
    #[test]
    fn a_stored_image_drawn_in_other_colours_is_drawn_again() {
        let (conn, person, left_out) = one_person();
        let desk = Categories::of_profile(&crate::memory_profile::desk_tests::desk());
        let recoloured = recoloured_desk();
        let mural = |categories: &Categories, now| {
            ensure(
                &conn,
                "p",
                std::slice::from_ref(&person),
                &left_out,
                categories,
                now,
            )
            .unwrap()
            .unwrap()
        };
        let first = mural(&desk, 1);
        let after = mural(&recoloured, 2);
        conn.execute("DELETE FROM mural_manifest", []).unwrap();
        let clean = mural(&recoloured, 3);
        assert_ne!(first.png, clean.png, "the colours change the pixels");
        assert_eq!(
            after.png, clean.png,
            "the image drawn in the old colours was served"
        );
        // The mural's identity in the head is its layout either way.
        assert_eq!(after.content_hash, first.content_hash);
    }

    /// A coding mural keeps the plugin's key, the layout's checksum, so an
    /// image either side stored before is served as it is; another pack's
    /// colours give the same layout another key.
    #[test]
    fn a_mural_in_the_coding_colours_keeps_the_layout_key() {
        let (conn, person, left_out) = one_person();
        let stored_key = || -> String {
            conn.query_row("SELECT content_hash FROM mural_manifest", [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        let coding = ensure(
            &conn,
            "p",
            std::slice::from_ref(&person),
            &left_out,
            Categories::bundled(),
            1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(stored_key(), coding.content_hash);
        let desk = Categories::of_profile(&crate::memory_profile::desk_tests::desk());
        let drawn = ensure(
            &conn,
            "p",
            std::slice::from_ref(&person),
            &left_out,
            &desk,
            2,
        )
        .unwrap()
        .unwrap();
        assert_eq!(drawn.content_hash, coding.content_hash);
        assert_ne!(stored_key(), coding.content_hash);
    }
}
