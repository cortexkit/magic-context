//! Thalamus's recorded moves onto Antigravity (OpenCode 2 → agy, and Claude
//! Code → agy after an OpenCode 2 → Claude Code switch), from the card that
//! adds agy as a destination. The destination entries are agy steps named
//! `step-N`; nothing in the mover depends on a harness name or a mid shape,
//! and these tests hold that.

use super::{through, Fixture};
use crate::context_db::ContextDb;
use crate::move_in::{inspect_runner_list, MoveRequest};
use crate::store::{read_unsigned, Durable, Store};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::params;
use sha2::{Digest, Sha256};

const SUMS: &str = include_str!("../../testdata/thalamus-agy-move-lists-v1/SHA256SUMS");
const OPENCODE2: &[u8] =
    include_bytes!("../../testdata/thalamus-agy-move-lists-v1/opencode2-move-list.json");
const CLAUDE_CODE: &[u8] =
    include_bytes!("../../testdata/thalamus-agy-move-lists-v1/claude-code-move-list.json");

#[test]
fn agy_move_samples_match_their_checksums() {
    for (name, bytes) in [
        ("opencode2-move-list.json", OPENCODE2),
        ("claude-code-move-list.json", CLAUDE_CODE),
    ] {
        let expected = format!("{:x}  {name}", Sha256::digest(bytes));
        assert!(SUMS.lines().any(|line| line == expected), "{name}");
    }
}

/// The source chat as Magic Context would hold it before the move: three
/// summaries that end at the source's newest entry, and the message history
/// rows the search index keeps, keyed by the source's own numbering.
fn seeded(request: &MoveRequest) -> Fixture {
    let fixture = Fixture(tempfile::tempdir().unwrap());
    ContextDb::create_for_tests(&fixture.path("context.db")).unwrap();
    let conn = fixture.context();
    let source = source(request);
    let indexed: Vec<(i64, &str)> = request
        .messages
        .as_deref()
        .unwrap()
        .iter()
        .filter_map(|row| {
            Some((
                i64::try_from(row.source_entry.flatten()?).unwrap(),
                row.source_mid.as_deref().unwrap_or(&row.mid),
            ))
        })
        .collect();
    let count = indexed.len();
    let bounds = [
        (0, count / 3 - 1),
        (count / 3, 2 * count / 3 - 1),
        (2 * count / 3, count - 1),
    ];
    for (sequence, (first, last)) in bounds.into_iter().enumerate() {
        let (start, start_mid) = indexed[first];
        let (end, end_mid) = indexed[last];
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'Recorded agy move','Fixture summary','Fixture summary',1)",
            params![source.session, source.harness, sequence as i64 + 1, start, end, start_mid, end_mid],
        )
        .unwrap();
    }
    for (ordinal, mid) in &indexed {
        conn.execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             VALUES (?1,?2,?3,?4,'fixture-digest','hash','user',1)",
            params![source.session, source.harness, mid, ordinal],
        )
        .unwrap();
    }
    Store::open(&fixture.path("sessions.db"))
        .unwrap()
        .save(
            &source,
            &Durable {
                version: 3,
                preset: Some("head".into()),
                ..Default::default()
            },
        )
        .unwrap();
    fixture
}

fn source(request: &MoveRequest) -> SessionRef {
    SessionRef::new(
        &request.session.runner,
        request.source_harness.as_deref().unwrap(),
        request.source_session.as_deref().unwrap(),
    )
}

fn destination_mid(request: &MoveRequest, entry: u64) -> &str {
    &request
        .messages
        .as_deref()
        .unwrap()
        .iter()
        .find(|row| row.entry == Some(entry))
        .unwrap()
        .mid
}

fn installs_with_a_cut_before_the_newest_step(bytes: &[u8]) {
    let request: MoveRequest = serde_json::from_slice(bytes).unwrap();
    assert_eq!(request.session.harness, "antigravity");
    assert!(request.source_runner_entries && request.changes_name());
    let fixture = seeded(&request);
    let report = inspect_runner_list(
        &ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
        &Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
        &request,
    )
    .unwrap();
    assert!(report.details.is_empty(), "{:?}", report.details);

    let moved = fixture.run(&request).unwrap();
    let newest = request.newest.ordinal;
    assert_eq!(through(&moved), Some(destination_mid(&request, newest - 1)));
    let wire = serde_json::to_value(&moved).unwrap();
    let edits = wire["view"]["edits"].as_array().unwrap();
    assert_eq!(edits[0]["message"]["id"], "magic-context:m0");
    assert_eq!(edits[1]["message"]["id"], "magic-context:m1");
    assert_eq!(edits.last().unwrap()["op"], "cut");

    // The summaries now sit under the agy chat, in its numbering: the last
    // one ends where the source's newest summarized message landed, its
    // added destination rows included.
    let target = &request.session;
    let (end, end_mid): (u64, String) = fixture
        .context()
        .query_row(
            "SELECT end_message,end_message_id FROM compartments
             WHERE session_id=?1 AND harness=?2 ORDER BY sequence DESC LIMIT 1",
            params![target.session, target.harness],
            |row| Ok((read_unsigned(row, 0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(end_mid.starts_with("step-"), "{end_mid}");
    assert_eq!(destination_mid(&request, end), end_mid);
}

#[test]
fn an_opencode2_to_agy_move_installs_with_a_cut_before_the_newest_step() {
    installs_with_a_cut_before_the_newest_step(OPENCODE2);
}

#[test]
fn a_claude_code_to_agy_move_installs_with_a_cut_before_the_newest_step() {
    installs_with_a_cut_before_the_newest_step(CLAUDE_CODE);
}

fn move_recorded_rows_after_a_closed_border(bytes: &[u8]) {
    use crate::move_in::{inspect_move_list, move_list_from_runner, MoveList};
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
        view::{Edit, EditOp, View},
    };
    use serde_json::{json, Value};

    let mut wire: Value = serde_json::from_slice(bytes).unwrap();
    let mut last_source = json!({"ordinal":1,"mid":"closed"});
    let mut sealed_rows = Vec::new();
    for row in wire["messages"].as_array_mut().unwrap() {
        let ordinal = row["entry"].as_u64().unwrap() + 1;
        let mid = row["mid"].as_str().unwrap();
        let mut part = Part::new(
            "p",
            PartBody::Text {
                text: "Fixture entry".into(),
            },
        );
        part.tag = Some(ordinal);
        let entry = Entry::new(
            ordinal,
            mid,
            Role::User,
            ordinal * 1000,
            vec![part.compact()],
        );
        let from = if let Some(source) = row["source_entry"].as_u64() {
            let source = source + 1;
            let mid = row["source_mid"].as_str().unwrap();
            last_source = json!({"ordinal":source,"mid":mid});
            vec![json!({"ordinal":source,"mid":mid,"parts":[{"id":"p","to":["p"]}]})]
        } else {
            // Recorded result steps used to carry no source ordinal. The
            // sealed list names the source they continue.
            let mut continued = last_source.clone();
            continued["parts"] = json!([]);
            vec![continued]
        };
        sealed_rows.push(json!({"entry":entry,"source":from}));
        row["entry"] = ordinal.into();
        if let Some(source) = row["source_entry"].as_u64() {
            row["source_entry"] = (source + 1).into();
        }
    }
    wire["newest"]["ordinal"] = (wire["newest"]["ordinal"].as_u64().unwrap() + 1).into();
    let legacy: MoveRequest = serde_json::from_value(wire.clone()).unwrap();
    let fixture = seeded(&legacy);
    let source = source(&legacy);
    fixture
        .context()
        .execute(
            "UPDATE compartments SET start_message=1,start_message_id='closed'
         WHERE session_id=?1 AND harness=?2 AND sequence=1",
            params![source.session, source.harness],
        )
        .unwrap();
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let mut state = store.load(&source).unwrap();
    state.cut = Some(1);
    state.newest_applied = 3;
    store.save(&source, &state).unwrap();

    wire["list_version"] = 2.into();
    wire["sealed_through"] = json!({"ordinal":1,"mid":"closed","tag_checkpoint":1});
    wire["source_newest"] = last_source;
    wire["view"] = json!(View::seal(
        3,
        vec![Edit::new(
            3,
            EditOp::Cut {
                through: "closed".into()
            }
        )]
    ));
    wire["messages"] = json!(sealed_rows);
    let list = MoveList::from_slice(&serde_json::to_vec(&wire).unwrap()).unwrap();
    let config = crate::pass::Settings::default().into();
    let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    let checked = inspect_move_list(&db, &store, &list, &source.runner, &config).unwrap();
    assert!(checked.details.is_empty(), "{:?}", checked.details);
    let moved = move_list_from_runner(db, &store, &config, &list, &source.runner).unwrap();
    assert_eq!(
        through(&moved),
        Some(destination_mid(&legacy, legacy.newest.ordinal - 1))
    );
    assert_eq!(moved.tag_checkpoint, legacy.newest.ordinal);
    assert_eq!(
        store.load(&legacy.session).unwrap().move_floor.unwrap().mid,
        "closed"
    );
}

#[test]
fn closed_move_replays_the_recorded_opencode2_to_agy_rows() {
    move_recorded_rows_after_a_closed_border(OPENCODE2);
}

#[test]
fn closed_move_replays_the_recorded_claude_code_to_agy_rows() {
    move_recorded_rows_after_a_closed_border(CLAUDE_CODE);
}
