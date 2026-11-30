//! The history head and the mural of a session whose memory profile is the
//! test desk profile ([`crate::memory_profile::desk_tests`]): its groups and
//! banners come in that profile's order, under its colours, and a memory
//! the project filed under a coding tag comes after them.

use super::head_bytes_tests::{execute, head};
use super::*;
use crate::memory_profile::desk_tests;

/// The fixture's project memories under the desk categories: each category
/// id, its tag and the ids of its memories.
const DESK_ROWS: [(&str, &str, std::ops::RangeInclusive<i64>); 3] = [
    ("test.desk:places", "PLACES", 11..=16),
    ("test.desk:commitments", "COMMITMENTS", 21..=26),
    ("test.desk:people", "PEOPLE", 31..=36),
];

/// The head fixture's session ([`head`]), with the desk profile's memory
/// context and project memories under each desk category. The fixture's
/// own three memories stay, under coding tags.
fn desk_head(dir: &std::path::Path) -> (Session, Settings) {
    let (mut session, settings) = head(dir);
    session.set_memory_context(desk_tests::context());
    for (id, tag, ids) in DESK_ROWS {
        for row in ids {
            execute(
                &session,
                &format!(
                    "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                        importance, first_seen_at, created_at, updated_at, last_seen_at)
                     VALUES ({row}, 'project', 'own', '{id}', '{tag}', 'Desk memory {row} under {tag}.', 'desk-{row}',
                        50, 1, 1, 1, 1)"
                ),
            );
        }
    }
    (session, settings)
}

/// The tags of the groups in `block`, in order.
fn groups(block: &str) -> Vec<&str> {
    block
        .lines()
        .skip(1)
        .filter(|line| line.starts_with('<') && !line.starts_with("</"))
        .collect()
}

#[test]
fn a_desk_sessions_head_prints_the_desk_groups_in_the_profiles_order() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = desk_head(dir.path());
    session.render_head(&settings);
    let m0 = session.next_baseline.take().unwrap().m0.clone();
    let start = m0.find("<project-memory>").expect("a project block");
    let end = m0.find("</project-memory>").unwrap();
    assert_eq!(
        groups(&m0[start..end]),
        [
            "<PEOPLE>",
            "<COMMITMENTS>",
            "<PLACES>",
            // The project's memories under coding tags, by name.
            "<ARCHITECTURE>",
            "<NAMING>",
            "<PROJECT_RULES>"
        ]
    );
}

/// The RGB triples of a PNG the mural encodes: one IDAT chunk of unfiltered
/// rows.
fn pixels(png: &[u8]) -> Vec<[u8; 3]> {
    let width = u32::from_be_bytes(png[16..20].try_into().unwrap()) as usize;
    let length = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
    assert_eq!(&png[37..41], b"IDAT");
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&png[41..41 + length]).unwrap();
    raw.chunks(width * 3 + 1)
        .flat_map(|row| {
            row[1..]
                .chunks(3)
                .map(|pixel| [pixel[0], pixel[1], pixel[2]])
        })
        .collect()
}

#[test]
fn a_desk_sessions_mural_draws_the_desk_banners_in_the_profiles_order_and_colours() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, mut settings) = desk_head(dir.path());
    // Every project memory has a current cue, and the head's text has room
    // for few of them, so the mural shows the rest.
    let db = Arc::clone(session.db.as_ref().unwrap());
    db.with_connection(|conn| {
        let rows: Vec<(i64, String)> = conn
            .prepare("SELECT id, content FROM memories WHERE level = 'project'")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (id, content) in rows {
            conn.execute(
                "UPDATE memories SET mural_cue = ?2, mural_cue_hash = ?3 WHERE id = ?1",
                rusqlite::params![
                    id,
                    format!("cue {id}"),
                    crate::mural::content_hash(&content)
                ],
            )?;
        }
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
    settings.mural_enabled = true;
    settings.memory_budget_tokens = 60;
    settings.profile_budget_tokens = 0;
    session.conditions.accepts_images = Some(true);
    session.render_head(&settings);
    assert!(session
        .next_baseline
        .as_ref()
        .unwrap()
        .m0
        .contains(crate::mural::BLOCK));

    let (image, ids): (Vec<u8>, String) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT image, memory_ids_json FROM mural_manifest WHERE project_path = 'own'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    let tag_of = |id: i64| -> &'static str {
        DESK_ROWS
            .iter()
            .find(|(_, _, ids)| ids.contains(&id))
            .map_or_else(
                || match id {
                    1 => "PROJECT_RULES",
                    2 => "ARCHITECTURE",
                    _ => "NAMING",
                },
                |(_, tag, _)| *tag,
            )
    };
    let mut banners: Vec<&str> = serde_json::from_str::<Vec<i64>>(&ids)
        .unwrap()
        .into_iter()
        .map(tag_of)
        .collect();
    banners.dedup();
    // The desk categories in the profile's order, then the coding tags the
    // profile gives no colour, by name.
    let order = [
        "PEOPLE",
        "COMMITMENTS",
        "PLACES",
        "ARCHITECTURE",
        "NAMING",
        "PROJECT_RULES",
    ];
    assert!(banners.len() >= 4, "{banners:?}");
    assert_eq!(
        banners,
        order
            .iter()
            .copied()
            .filter(|tag| banners.contains(tag))
            .collect::<Vec<_>>()
    );
    for tag in &order[..3] {
        assert!(banners.contains(tag), "{tag} has no banner: {banners:?}");
    }

    let drawn = pixels(&image);
    let categories = crate::memory_categories::Categories::of_context(&desk_tests::context());
    for tag in &order[..3] {
        let colour = categories.colour(tag).unwrap();
        assert!(drawn.contains(&colour), "{tag}'s banner colour {colour:?}");
    }
    // The coding tags are drawn under the neutral colour, not the coding
    // profile's.
    assert!(drawn.contains(&[72, 78, 86]));
    for tag in ["ARCHITECTURE", "NAMING", "PROJECT_RULES"] {
        let coding = crate::memory_categories::Categories::bundled()
            .colour(tag)
            .unwrap();
        assert!(!drawn.contains(&coding), "{tag} drawn in the coding colour");
    }
}
