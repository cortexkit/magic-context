use super::{thalamus_fixture, through, Fixture};
use crate::move_in::{inspect_runner_list, MoveRequest};
use crate::move_renumber::{HostMessage, Numbering};
use crate::{
    context_db::ContextDb,
    store::{read_unsigned, Store},
};
use cortexkit_role_compaction::read::Cursor;
use rusqlite::params;
use serde_json::Value;
use sha2::{Digest, Sha256};

const README: &[u8] = include_bytes!("../../testdata/thalamus-harness-move-forward-1203/README.md");
const SUMS: &str = include_str!("../../testdata/thalamus-harness-move-forward-1203/SHA256SUMS");
const SYNTHETIC: &[u8] =
    include_bytes!("../../testdata/thalamus-harness-move-forward-1203/synthetic-move-list.json");

#[test]
fn thalamus_move_samples_match_the_recording_checksums() {
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS.as_bytes())),
        "c5e4153cdecc4b87b875ea4c36eade08d6cf4af8daeb354976b5976b1bcda09a"
    );
    // Keep the upstream manifest intact, but verify only the vendored files.
    for (name, bytes) in [
        ("README.md", README),
        ("move-list.json", thalamus_fixture::RECORDING),
        ("synthetic-move-list.json", SYNTHETIC),
    ] {
        let expected = format!("{:x}  {name}", Sha256::digest(bytes));
        assert!(SUMS.lines().any(|line| line == expected), "{name}");
    }
}

#[test]
fn thalamus_recorded_move_passes_list_validation_without_a_store() {
    let request: MoveRequest = serde_json::from_reader(thalamus_fixture::RECORDING).unwrap();
    assert!(request.source_runner_entries);
    assert!(request.changes_name());
    assert!(request.translates_ids());
    assert!(crate::preset::features(&request.preset).is_some());
    assert_eq!(request.newest.ordinal, 20);
    assert_eq!(
        request.newest.digest,
        "1adc9ffdab678749bccced348796300efebd8f28066bafdb87ad0e8207775dee"
    );
    let rows = request.messages.as_deref().unwrap();
    let numbering =
        Numbering::runner_for_move(rows, &request.newest, request.changes_name()).unwrap();
    assert_eq!(
        numbering.runner_cut(20),
        Some((19, destination(&request, 19)))
    );
}

#[test]
fn thalamus_synthetic_move_is_a_list_fragment_not_a_move_request() {
    let error = serde_json::from_reader::<_, MoveRequest>(SYNTHETIC).unwrap_err();
    assert!(error.to_string().starts_with("missing field"), "{error}");
    let fragment: Value = serde_json::from_slice(SYNTHETIC).unwrap();
    assert!(fragment.get("session").is_none());
    let rows: Vec<HostMessage> = serde_json::from_value(fragment["messages"].clone()).unwrap();
    // Numbering only needs the cursor's id and ordinal, not its digest. Probe
    // the row rules separately; the fragment still cannot be sent to move-in.
    let cursor = Cursor::new(
        fragment["newest"]["ordinal"].as_u64().unwrap(),
        fragment["newest"]["mid"].as_str().unwrap(),
        "",
    );
    Numbering::runner(&rows, &cursor).unwrap();
}

fn destination(request: &MoveRequest, ordinal: u64) -> &str {
    request
        .messages
        .as_deref()
        .unwrap()
        .iter()
        .find(|row| row.entry == Some(ordinal))
        .unwrap()
        .mid
        .as_str()
}

#[test]
fn thalamus_recorded_move_carries_history_and_retries_without_writes() {
    let request: MoveRequest = serde_json::from_reader(thalamus_fixture::RECORDING).unwrap();
    let fixture = Fixture(thalamus_fixture::fixture(&request));
    let source = thalamus_fixture::source(&request);
    let target = &request.session;
    let source_before = Store::open_for_move(&fixture.path("sessions.db"))
        .unwrap()
        .session_rows(&source)
        .unwrap();
    let before = fixture.bytes();
    let report = inspect_runner_list(
        &ContextDb::open_for_move(&fixture.path("context.db")).unwrap(),
        &Store::open_for_move(&fixture.path("sessions.db")).unwrap(),
        &request,
    )
    .unwrap();
    assert!(report.details.is_empty(), "{:?}", report.details);
    assert_eq!(report.unmapped_search_rows, 0);
    assert_eq!(report.fallback_ranges, 1);
    assert_eq!(report.consolidated_blocks, 0);
    assert!(fixture.bytes() == before, "first pass wrote to the stores");

    let moved = fixture.run(&request).unwrap();
    assert_eq!(through(&moved), Some(destination(&request, 19)));
    assert_eq!(moved.view.version, 1);
    let wire = serde_json::to_value(&moved).unwrap();
    let checksum = wire["view"]["checksum"].as_str().unwrap();
    assert_eq!(checksum.len(), 64);
    assert!(checksum.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(wire["tag_checkpoint"], 20);
    assert_eq!(wire["source_state_kept"], true);
    assert_eq!(wire["fallback_ranges"], 1);
    assert_eq!(wire.as_object().unwrap().len(), 4);
    let edits = wire["view"]["edits"].as_array().unwrap();
    assert_eq!(edits.len(), 3);
    assert_eq!(edits[0]["message"]["id"], "magic-context:m0");
    assert_eq!(edits[1]["message"]["id"], "magic-context:m1");
    assert_eq!(edits[2]["op"], "cut");
    let fence = fixture.fence(&target.harness, &target.session);
    assert_eq!(fence, fixture.fence(&source.harness, &source.session));
    assert_eq!(fence["view_checksum"], wire["view"]["checksum"]);
    assert_eq!(fence["cut"], destination(&request, 19));

    assert_history(&fixture, &request);
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    assert_eq!(store.session_rows(&source).unwrap(), source_before);
    assert_eq!(store.load(target).unwrap().cut, Some(19));
    drop(store);

    let first = serde_json::to_string(&moved).unwrap();
    let saved = fixture.bytes();
    let retry = fixture.run(&request).unwrap();
    assert_eq!(serde_json::to_string(&retry).unwrap(), first);
    assert!(fixture.bytes() == saved, "retry wrote to the stores");
}

fn assert_history(fixture: &Fixture, request: &MoveRequest) {
    let conn = fixture.context();
    let target = &request.session;
    let summary_rows: Vec<(u64, u64, String, String)> = conn
        .prepare(
            "SELECT start_message,end_message,start_message_id,end_message_id
         FROM compartments WHERE session_id=?1 AND harness=?2 ORDER BY sequence",
        )
        .unwrap()
        .query_map(params![target.session, target.harness], |row| {
            Ok((
                read_unsigned(row, 0)?,
                read_unsigned(row, 1)?,
                row.get(2)?,
                row.get(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        summary_rows,
        [(1, 5), (6, 11), (12, 19)].map(|(start, end)| {
            (
                start,
                end,
                destination(request, start).to_owned(),
                destination(request, end).to_owned(),
            )
        })
    );

    for (term, entry, text) in [
        ("sapphiremerged", 1, "first question\nsapphiremerged"),
        ("amethystmerged", 11, "later question\namethystmerged"),
    ] {
        let hits: Vec<(u64, String, String, String)> = conn.prepare(
            "SELECT f.message_ordinal,f.message_id,f.content,s.source_version
             FROM message_history_fts f JOIN message_history_source s USING (session_id,message_id,message_ordinal)
             WHERE message_history_fts MATCH ?1 AND f.session_id=?2 AND s.harness=?3",
        ).unwrap().query_map(params![term, target.session, target.harness], |row| {
            Ok((read_unsigned(row, 0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        }).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(
            hits,
            [(
                entry,
                destination(request, entry).into(),
                text.into(),
                String::new()
            )]
        );
    }
    let evidence: (String, i64, i64, String) = conn
        .query_row(
            "SELECT source_session_id,start_ordinal,end_ordinal,joined_text
         FROM memory_fact_blocks WHERE publication_id='fixture-publication'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        evidence,
        (target.session.clone(), 11, 11, "amethystmerged".into())
    );

    let source = thalamus_fixture::source(request);
    for (table, expected) in [
        ("compartments", 3),
        ("message_history_source", 18),
        ("message_history_fts", 18),
        ("message_fts_rowid_map", 18),
    ] {
        let count = |session: &str| {
            conn.query_row(
                &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                [session],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(
            (count(&source.session), count(&target.session)),
            (0, expected),
            "{table}"
        );
    }
}
