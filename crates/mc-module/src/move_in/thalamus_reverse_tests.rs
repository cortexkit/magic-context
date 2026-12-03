use super::{thalamus_reverse_fixture as recorded, through, Fixture};
use crate::move_in::{inspect_runner_list, MoveRequest};
use crate::move_renumber::Numbering;
use crate::{
    context_db::ContextDb,
    store::{read_unsigned, Store},
};
use rusqlite::params;
use sha2::{Digest, Sha256};

const README: &[u8] = include_bytes!("../../testdata/thalamus-harness-move-reverse-1203/README.md");
const SUMS: &str = include_str!("../../testdata/thalamus-harness-move-reverse-1203/SHA256SUMS");

#[test]
fn thalamus_reverse_move_samples_match_the_recording_checksums() {
    assert_eq!(
        format!("{:x}", Sha256::digest(SUMS.as_bytes())),
        "308ef714454764d4c18dfaac094e6957082e4c40541db15b6c189607a407db31"
    );
    // Keep the upstream manifest intact, but verify only the vendored files.
    // This manifest names files with a leading `./`.
    for (name, bytes) in [
        ("README.md", README),
        ("move-list.json", recorded::RECORDING),
    ] {
        let expected = format!("{:x}  ./{name}", Sha256::digest(bytes));
        assert!(SUMS.lines().any(|line| line == expected), "{name}");
    }
}

#[test]
fn thalamus_recorded_reverse_move_passes_list_validation_without_a_store() {
    let request: MoveRequest = serde_json::from_reader(recorded::RECORDING).unwrap();
    assert!(request.source_runner_entries);
    assert!(request.changes_name());
    assert!(request.translates_ids());
    assert!(crate::preset::features(&request.preset).is_some());
    assert_eq!(
        (
            request.source_harness.as_deref(),
            request.source_session.as_deref()
        ),
        (
            Some("claude-code"),
            Some("3568747a-6af9-4b78-bd3e-c6db7c89a5ac")
        )
    );
    assert_eq!(
        (
            request.session.harness.as_str(),
            request.session.session.as_str()
        ),
        ("opencode2", "ses_91ce584bb0d0442ba4f69f53e3ce4096")
    );
    assert_eq!(request.newest.ordinal, 22);
    assert_eq!(
        request.newest.digest,
        "a6e60f52ed20c046f31bcd2e5e10b0e4e7b6dfde59c2d810b76020c7a46aec95"
    );
    let rows = request.messages.as_deref().unwrap();
    assert_eq!(rows.len(), 22);
    for (ordinal, row) in (1..).zip(rows) {
        assert_eq!(
            (row.source_entry, row.entry),
            (Some(Some(ordinal)), Some(ordinal))
        );
        assert!(row.source_mid.is_some() && !row.added && row.merged_into.is_none());
    }
    // The newest source id has a different form from the other Claude Code
    // ids; the list rules compare ids as exact strings only.
    assert_eq!(rows[21].source_mid.as_deref(), Some("msg_standin_0001"));
    let numbering =
        Numbering::runner_for_move(rows, &request.newest, request.changes_name()).unwrap();
    assert_eq!(
        numbering.runner_cut(21),
        Some((21, destination(&request, 21)))
    );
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
fn thalamus_recorded_reverse_move_carries_history_and_chain_and_retries_without_writes() {
    let request: MoveRequest = serde_json::from_reader(recorded::RECORDING).unwrap();
    let fixture = Fixture(recorded::fixture(&request));
    let source = recorded::source(&request);
    let target = &request.session;
    // The earlier forward move committed one record under both of its keys.
    let earlier = fixture.fence(recorded::EARLIER_HARNESS, recorded::EARLIER_SESSION);
    assert_eq!(fixture.fence(&source.harness, &source.session), earlier);
    assert_eq!(
        (&earlier["harness"], &earlier["session"], &earlier["state"]),
        (
            &source.harness.as_str().into(),
            &source.session.as_str().into(),
            &"moved".into()
        )
    );
    assert!(earlier.get("previous_move").is_none());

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
    assert_eq!(report.fallback_ranges, 0);
    assert_eq!(report.consolidated_blocks, 0);
    assert!(fixture.bytes() == before, "first pass wrote to the stores");

    let moved = fixture.run(&request).unwrap();
    // The cut goes through the entry before the newest; the newest stays shown.
    assert_eq!(through(&moved), Some(destination(&request, 21)));
    assert_eq!(moved.view.version, 1);
    let wire = serde_json::to_value(&moved).unwrap();
    assert!(!wire.to_string().contains(destination(&request, 22)));
    let checksum = wire["view"]["checksum"].as_str().unwrap();
    assert_eq!(checksum.len(), 64);
    assert!(checksum.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(wire["tag_checkpoint"], 24);
    assert_eq!(wire["source_state_kept"], true);
    assert_eq!(wire.as_object().unwrap().len(), 3);
    let edits = wire["view"]["edits"].as_array().unwrap();
    assert_eq!(edits.len(), 3);
    assert_eq!(edits[0]["message"]["id"], "magic-context:m0");
    assert_eq!(edits[1]["message"]["id"], "magic-context:m1");
    assert_eq!(edits[2]["op"], "cut");

    let fence = fixture.fence(&target.harness, &target.session);
    assert_eq!(fence, fixture.fence(&source.harness, &source.session));
    assert_eq!(fence["view_checksum"], wire["view"]["checksum"]);
    assert_eq!(fence["cut"], destination(&request, 21));
    assert_eq!(fence["tag_checkpoint"], 24);
    assert_eq!(
        (&fence["source_harness"], &fence["source_session"]),
        (
            &source.harness.as_str().into(),
            &source.session.as_str().into()
        )
    );
    // The overwritten incoming fence is carried whole; the earlier chat's
    // own fence stays as the forward move left it.
    assert_eq!(fence["previous_move"], earlier);
    assert_eq!(
        fixture.fence(recorded::EARLIER_HARNESS, recorded::EARLIER_SESSION),
        earlier
    );

    assert_history(&fixture, &request);
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    assert_eq!(store.session_rows(&source).unwrap(), source_before);
    assert_eq!(store.load(target).unwrap().cut, Some(21));
    drop(store);

    // Resent before the destination runner loads its state: the saved reply,
    // byte for byte, and no store write.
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
        recorded::SUMMARIES.map(|(start, end)| {
            (
                start,
                end,
                destination(request, start).to_owned(),
                destination(request, end).to_owned(),
            )
        })
    );

    for (term, entry) in [
        ("sapphirereverse", 3),
        ("amethystreverse", 12),
        // The newest entry, whose source id is the stand-in id.
        ("topazreverse", 22),
    ] {
        let hits: Vec<(u64, String, String, String)> = conn.prepare(
            "SELECT f.message_ordinal,f.message_id,f.content,s.source_version
             FROM message_history_fts f JOIN message_history_source s USING (session_id,message_id,message_ordinal)
             WHERE message_history_fts MATCH ?1 AND f.session_id=?2 AND s.harness=?3",
        ).unwrap().query_map(params![term, target.session, target.harness], |row| {
            Ok((read_unsigned(row, 0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        }).unwrap().collect::<Result<_, _>>().unwrap();
        // No row is merged, so each keeps the runner digest it was indexed
        // with; only merged rows have their digest cleared.
        assert_eq!(
            hits,
            [(
                entry,
                destination(request, entry).into(),
                recorded::text(entry),
                "fixture-digest".into()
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
        (target.session.clone(), 12, 12, "amethystreverse".into())
    );
    let facts: Vec<(String, String, String)> = conn
        .prepare("SELECT session_id,harness,content FROM session_facts")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        facts,
        [(
            target.session.clone(),
            target.harness.clone(),
            "Recorded move fact".into()
        )]
    );

    let source = recorded::source(request);
    for (table, expected) in [
        ("compartments", 3),
        ("message_history_source", 22),
        ("message_history_fts", 22),
        ("message_fts_rowid_map", 22),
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
            (
                count(recorded::EARLIER_SESSION),
                count(&source.session),
                count(&target.session)
            ),
            (0, 0, expected),
            "{table}"
        );
    }
}
