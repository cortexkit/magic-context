use super::{ContextDb, MoveRequest, Store};
use cortexkit_role_compaction::read::SessionRef;
use rusqlite::params;

pub(super) const RECORDING: &[u8] =
    include_bytes!("../../testdata/thalamus-harness-move-forward-1203/move-list.json");

pub(super) fn source(request: &MoveRequest) -> SessionRef {
    SessionRef::new(
        &request.session.runner,
        request.source_harness.as_deref().unwrap(),
        request.source_session.as_deref().unwrap(),
    )
}

pub(super) fn fixture(request: &MoveRequest) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let context = dir.path().join("context.db");
    ContextDb::create_for_tests(&context).unwrap();
    let conn = crate::context_db::open_connection(&context, Default::default()).unwrap();
    let source = source(request);
    let indexed: Vec<_> = request
        .messages
        .as_ref()
        .unwrap()
        .iter()
        .filter_map(|row| {
            Some((
                i64::try_from(row.source_entry.flatten()?).unwrap(),
                row.source_mid.as_deref().unwrap(),
            ))
        })
        .collect();
    assert_eq!(
        indexed.iter().map(|(entry, _)| *entry).collect::<Vec<_>>(),
        (1..=20).collect::<Vec<_>>()
    );

    // The recording names the source entries but contains no Magic Context
    // summary or search text. Seed those independently of the destination map.
    let mid_at = |ordinal: i64| indexed.iter().find(|row| row.0 == ordinal).unwrap().1;
    for (sequence, start, end) in [(1, 1, 5), (2, 6, 12), (3, 13, 19)] {
        conn.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'Recorded move fixture','Fixture summary','Fixture summary',1)",
            params![source.session, source.harness, sequence, start, end, mid_at(start), mid_at(end)],
        ).unwrap();
    }
    for (ordinal, mid) in indexed {
        let text = match ordinal {
            1 => "first question".into(),
            2 => "sapphiremerged".into(),
            11 => "later question".into(),
            12 => "amethystmerged".into(),
            _ => format!("fixture message {ordinal}"),
        };
        conn.execute(
            "INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             VALUES (?1,?2,?3,?4,'fixture-digest','hash','user',1)",
            params![source.session, source.harness, mid, ordinal],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
             VALUES (?1,?2,?3,?1,'user',?4)",
            params![ordinal, source.session, mid, text],
        ).unwrap();
        conn.execute(
            "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
             VALUES (?1,?2,?2,?2)",
            params![source.session, ordinal],
        ).unwrap();
    }
    conn.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES ('fixture-publication','fixture-project',?1)",
        [&source.session],
    ).unwrap();
    conn.execute(
        "INSERT INTO memory_fact_blocks(publication_id,source_session_id,start_ordinal,end_ordinal,role,parts_json,joined_text)
         VALUES ('fixture-publication',?1,12,12,'user','[\"amethystmerged\"]','amethystmerged')",
        [&source.session],
    ).unwrap();
    Store::open(&dir.path().join("sessions.db"))
        .unwrap()
        .save(
            &source,
            &super::Durable {
                version: 3,
                preset: Some("head".into()),
                ..Default::default()
            },
        )
        .unwrap();
    dir
}
