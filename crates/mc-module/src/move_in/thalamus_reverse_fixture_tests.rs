use super::{move_in, ContextDb, MoveRequest, Settings, Store};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub(super) const RECORDING: &[u8] =
    include_bytes!("../../testdata/thalamus-harness-move-reverse-1203/move-list.json");

/// The synthetic OpenCode 2 chat that the recorded Claude Code chat came from.
/// The recording names only the Claude Code side; the fixture first moves this
/// chat there with the real mover, so the source of the recorded move carries
/// the inbound runner fence that the earlier forward move commits.
pub(super) const EARLIER_HARNESS: &str = "opencode2";
pub(super) const EARLIER_SESSION: &str = "ses_harness_move_earlier";

pub(super) fn source(request: &MoveRequest) -> SessionRef {
    SessionRef::new(
        &request.session.runner,
        request.source_harness.as_deref().unwrap(),
        request.source_session.as_deref().unwrap(),
    )
}

fn earlier_mid(ordinal: u64) -> String {
    format!("msg_earlier_{ordinal:04}")
}

/// Search text seeded for each source entry; the tests look up the unique
/// words to find a moved message under its destination id.
pub(super) fn text(ordinal: u64) -> String {
    match ordinal {
        3 => "tool turn\nsapphirereverse".into(),
        12 => "amethystreverse".into(),
        22 => "standin reply\ntopazreverse".into(),
        _ => format!("fixture message {ordinal}"),
    }
}

/// Summary ranges on the source side, in source entries. They cover every
/// entry before the newest one, as a translated move requires.
pub(super) const SUMMARIES: [(u64, u64); 3] = [(1, 5), (6, 12), (13, 21)];

/// Stores whose Claude Code chat has the recorded source ids and ordinals,
/// reached by an earlier forward move from a synthetic OpenCode 2 chat.
pub(super) fn fixture(request: &MoveRequest) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("context.db");
    let sessions = dir.path().join("sessions.db");
    ContextDb::create_for_tests(&context).unwrap();
    let source = source(request);
    let recorded: Vec<(u64, String)> = request
        .messages
        .as_deref()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.source_entry.flatten().unwrap(),
                row.source_mid.clone().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        recorded.iter().map(|(entry, _)| *entry).collect::<Vec<_>>(),
        (1..=22).collect::<Vec<_>>()
    );

    let conn = crate::context_db::open_connection(&context, Default::default()).unwrap();
    for (sequence, (start, end)) in (1..).zip(SUMMARIES) {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'Recorded move fixture','Fixture summary','Fixture summary',1)",
            params![EARLIER_SESSION, EARLIER_HARNESS, sequence, start as i64, end as i64, earlier_mid(start), earlier_mid(end)],
        ).unwrap();
    }
    for &(ordinal, _) in &recorded {
        let signed = ordinal as i64;
        conn.execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             VALUES (?1,?2,?3,?4,'fixture-digest','hash','user',1)",
            params![EARLIER_SESSION, EARLIER_HARNESS, earlier_mid(ordinal), signed],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
             VALUES (?1,?2,?3,?1,'user',?4)",
            params![signed, EARLIER_SESSION, earlier_mid(ordinal), text(ordinal)],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
             VALUES (?1,?2,?2,?2)",
            params![EARLIER_SESSION, signed],
        ).unwrap();
    }
    conn.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES ('fixture-publication','fixture-project',?1)",
        [EARLIER_SESSION],
    ).unwrap();
    conn.execute(
        "INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
         VALUES ('fixture-publication',?1,12,12,'user','[\"amethystreverse\"]','amethystreverse')",
        [EARLIER_SESSION],
    ).unwrap();
    conn.execute(
        "INSERT INTO session_facts(session_id,harness,category,content,created_at,updated_at)
         VALUES (?1,?2,'architecture','Recorded move fact',1,1)",
        params![EARLIER_SESSION, EARLIER_HARNESS],
    )
    .unwrap();
    drop(conn);
    let earlier = SessionRef::new(&request.session.runner, EARLIER_HARNESS, EARLIER_SESSION);
    Store::open(&sessions)
        .unwrap()
        .save(
            &earlier,
            &super::Durable {
                version: 3,
                preset: Some("head".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // The earlier move uses the recorded request with the keys swapped: the
    // recorded source ids become its destination ids, so afterwards the
    // Claude Code chat holds everything under the ids the recording names.
    let mut forward: Value = serde_json::from_slice(RECORDING).unwrap();
    forward["session"] = json!({
        "runner": request.session.runner,
        "harness": source.harness,
        "session": source.session,
    });
    forward["source_harness"] = EARLIER_HARNESS.into();
    forward["source_session"] = EARLIER_SESSION.into();
    forward["messages"] = recorded
        .iter()
        .map(|(entry, mid)| {
            json!({"entry": entry, "mid": mid, "source_entry": entry, "source_mid": earlier_mid(*entry)})
        })
        .collect();
    forward["newest"] = json!({
        "ordinal": 22,
        "mid": recorded[21].1,
        "digest": "fixture-earlier-move-newest-digest",
    });
    forward["now"] = json!(request.now - 3_600_000);
    forward["tag_floor"] = json!(20);
    let forward: MoveRequest = serde_json::from_value(forward).unwrap();
    move_in(
        ContextDb::open_for_move(&context).unwrap(),
        &Store::open_for_move(&sessions).unwrap(),
        &Settings::default().into(),
        &forward,
    )
    .unwrap();

    // Pin the claim this fixture makes: the recorded source side, by id and
    // ordinal, and nothing left under the earlier chat.
    let conn = Connection::open(&context).unwrap();
    let mid_at = |ordinal: u64| recorded[usize::try_from(ordinal).unwrap() - 1].1.clone();
    let ranges: Vec<(i64, i64, String, String)> = conn
        .prepare(
            "SELECT start_message,end_message,start_message_id,end_message_id
             FROM compartments WHERE session_id=?1 AND harness=?2 ORDER BY sequence",
        )
        .unwrap()
        .query_map(params![source.session, source.harness], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        ranges,
        SUMMARIES.map(|(start, end)| (start as i64, end as i64, mid_at(start), mid_at(end)))
    );
    let indexed: Vec<(i64, String)> = conn
        .prepare(
            "SELECT message_ordinal,message_id FROM message_history_source
             WHERE session_id=?1 AND harness=?2 ORDER BY message_ordinal",
        )
        .unwrap()
        .query_map(params![source.session, source.harness], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        indexed,
        recorded
            .iter()
            .map(|(entry, mid)| (*entry as i64, mid.clone()))
            .collect::<Vec<_>>()
    );
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_source WHERE session_id=?1",
            [EARLIER_SESSION],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
    dir
}
