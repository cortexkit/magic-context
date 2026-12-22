use super::*;
use crate::agent_data::journal::{Journal, Moving, MovingState};
use crate::move_in::tests::memory_scan_measurement::{
    seed_other_search_chunk, seed_search_rows_for,
};
use crate::store::Durable;

const LARGE: (&str, &str) = ("opencode2", "fixture-large");
const TAIL: (&str, &str) = ("pi", "fixture-tail");
const CLAUDE: (&str, &str) = ("claude-code", "fixture-claude");
const BROCA: (&str, &str) = ("runner", "fixture-broca");
const HELD: (&str, &str) = ("pi", "fixture-held");
const RETIRED: (&str, &str) = ("claude-code", "fixture-retired");
const MOVING: (&str, &str) = ("opencode2", "fixture-moving");
const SEVERAL_GAPS: (&str, &str) = ("pi", "fixture-summary-gaps");
const FIRST_WRAP: (&str, &str) = ("opencode2", "fixture-first-wrap");
const NO_ROWS: (&str, &str) = ("pi", "fixture-no-rows");
const GAP: (&str, &str) = ("pi", "fixture-coordinate-gap");
const NO_TIP: (&str, &str) = ("pi", "fixture-tip-disagrees");
const ADJACENT_END: (&str, &str) = ("pi", "fixture-adjacent-summary-end");
const OWNER_END_GAP: (&str, &str) = ("runner", "fixture-owner-end-hidden-gap");
const MISMATCHED_END: (&str, &str) = ("pi", "fixture-mismatched-summary-end");
const DEAD_BOUNDARY: (&str, &str) = ("opencode2", "fixture-dead-boundary");
const LIVE_BOUNDARY: (&str, &str) = ("opencode2", "fixture-live-boundary");
const BOUNDARY_RANGES: [(u64, u64); 5] = [(1, 1), (2, 3), (4, 5), (6, 7), (8, 9)];
const BOUNDARY_MESSAGES: i64 = 10;
const CITING_MEMORY: &str = "fixture-citing-memory";

fn name((h, s): (&str, &str)) -> Name {
    Name::new(h, s)
}

pub(super) fn apply_control(
    control: Control,
    service: &Pair,
    reference: &Pair,
    moved_to: &Name,
) -> Result<()> {
    match control {
        Control::ExtraOtherRow => {
            let conn =
                crate::sqlite_checkpoint::open_context(&service.context, Default::default())?;
            if conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,'unexpected',1)", params![CLAUDE.1, CLAUDE.0])? != 1 {
                return Err("other-chat control did not write its row".into());
            }
        }
        Control::ChangedMovedRow => {
            let conn = Connection::open(&reference.sessions)?;
            if conn.execute(
                "UPDATE sessions SET state=state || ' ' WHERE harness=?1 AND session=?2",
                params![moved_to.harness, moved_to.session],
            )? != 1
            {
                return Err("moved-row control did not write its row".into());
            }
        }
        Control::StaleMemoryCitation => {
            let conn =
                crate::sqlite_checkpoint::open_context(&reference.context, Default::default())?;
            // Both the old and new session IDs are in scope. A stale ID must
            // fail the moved-row comparison, not the untouched-row digest.
            let citation: String = conn.query_row(
                "SELECT json_set(json_extract(metadata_json, '$.source_candidate_provenance'), '$[1].session_id', ?1)
                 FROM memories WHERE normalized_hash=?2 AND source_session_id IS NULL
                 AND json_extract(json_extract(metadata_json, '$.source_candidate_provenance'), '$[1].session_id')=?3",
                params![LARGE.1, CITING_MEMORY, moved_to.session],
                |row| row.get(0),
            )?;
            if conn.execute(
                "UPDATE memories SET metadata_json=json_set(metadata_json, '$.source_candidate_provenance', ?1)
                 WHERE normalized_hash=?2",
                params![citation, CITING_MEMORY],
            )? != 1
            {
                return Err("stale memory citation control did not write its row".into());
            }
        }
        Control::CorruptPosting | Control::ChangeDocument => {
            let conn =
                crate::sqlite_checkpoint::open_context(&service.context, Default::default())?;
            let doc: i64 = conn.query_row(
                "SELECT rowid FROM message_history_fts WHERE session_id=?1 AND message_ordinal=1",
                [CLAUDE.1],
                |row| row.get(0),
            )?;
            if control == Control::ChangeDocument {
                if conn.execute(
                    "UPDATE message_history_fts_content SET c4=c4 || ' changed' WHERE id=?1",
                    [doc],
                )? != 1
                {
                    return Err("document control did not write its row".into());
                }
            } else {
                // Build structurally valid segments with a different token in
                // just one document, then transplant the index but not its
                // content or token counts. A plain content scan still agrees.
                conn.execute_batch("CREATE VIRTUAL TABLE temp.posting_donor USING fts5(session_id UNINDEXED,message_ordinal UNINDEXED,message_id UNINDEXED,role,content,tokenize='porter unicode61')")?;
                conn.execute("INSERT INTO temp.posting_donor(rowid,session_id,message_ordinal,message_id,role,content)
                   SELECT rowid,session_id,message_ordinal,message_id,role,
                          CASE rowid WHEN ?1 THEN 'altered' || substr(content,9) ELSE content END FROM main.message_history_fts",[doc])?;
                conn.execute_batch(
                    "BEGIN IMMEDIATE;
                    DELETE FROM main.message_history_fts_data;
                    INSERT INTO main.message_history_fts_data SELECT * FROM temp.posting_donor_data;
                    DELETE FROM main.message_history_fts_idx;
                    INSERT INTO main.message_history_fts_idx SELECT * FROM temp.posting_donor_idx;
                    COMMIT;",
                )?;
            }
        }
        Control::None
        | Control::OmittedMessage
        | Control::PruneFreshDecision
        | Control::CheckFixtureEndpoints => {}
    }
    Ok(())
}

pub(super) fn apply_startup_control(control: Control, pair: &Pair) -> Result<()> {
    if control == Control::PruneFreshDecision {
        let rows = Connection::open(&pair.sessions)?.execute(
            "DELETE FROM view_decisions WHERE harness=?1 AND session=?2 AND view_version=2",
            params![LARGE.0, LARGE.1],
        )?;
        if rows != 1 {
            return Err("fresh decision control did not remove its row".into());
        }
    }
    Ok(())
}

fn populate(dir: &Path) -> Result<Pair> {
    populate_with_large(dir, 128)
}

fn populate_with_large(dir: &Path, large: i64) -> Result<Pair> {
    let context = dir.join("context.db");
    let sessions = dir.join("sessions.db");
    let db = ContextDb::create_for_tests(&context)?;
    let store = Store::open(&sessions)?;
    let mut conn = crate::sqlite_checkpoint::open_context(&context, Default::default())?;
    let journal_path = crate::agent_data::journal::path(&context);
    let journal = Journal::load(journal_path.clone());
    let large_summaries = [(1, 25), (26, 60), (61, large as u64 - 1)];
    for (chat, size, ranges) in [
        (LARGE, large, large_summaries.as_slice()),
        (TAIL, 24, &[(1, 7)][..]),
        (CLAUDE, 18, &[(1, 17)][..]),
        (BROCA, 14, &[(1, 13)][..]),
        (HELD, 10, &[(1, 9)][..]),
        (RETIRED, 7, &[(1, 6)][..]),
        (MOVING, 6, &[(1, 5)][..]),
        (SEVERAL_GAPS, 9, &[(2, 3), (5, 7)][..]),
        (FIRST_WRAP, 8, &[][..]),
        (NO_ROWS, 0, &[][..]),
        (GAP, 4, &[][..]),
        (NO_TIP, 4, &[][..]),
        (ADJACENT_END, 13, &[(1, 3), (4, 9), (10, 12)][..]),
        (OWNER_END_GAP, 10, &[(1, 3), (5, 7)][..]),
        (MISMATCHED_END, 130, &[(1, 12)][..]),
        (DEAD_BOUNDARY, BOUNDARY_MESSAGES, &BOUNDARY_RANGES[..]),
        (LIVE_BOUNDARY, BOUNDARY_MESSAGES, &BOUNDARY_RANGES[..]),
    ] {
        let (harness, id) = chat;
        let key = SessionRef::new(target_runner(harness).unwrap(), harness, id);
        let tx = conn.transaction()?;
        seed_search_rows_for(&tx, id, harness, size, false, true);
        if chat == GAP {
            tx.execute(
                "DELETE FROM message_history_source WHERE session_id=?1 AND message_ordinal=2",
                [id],
            )?;
        }
        if chat == OWNER_END_GAP {
            // The stored end names the assistant just before its generated
            // result. The following user entry is outside both summaries.
            tx.execute(
                "UPDATE message_history_source SET role='assistant',
                    message_id=CASE WHEN message_ordinal=3 THEN 'gfixture.3' ELSE message_id END
                 WHERE session_id=?1 AND harness=?2 AND message_ordinal IN (2,3,5)",
                params![id, harness],
            )?;
            tx.execute(
                "UPDATE message_history_fts SET role='assistant',
                    message_id=CASE WHEN message_ordinal=3 THEN 'gfixture.3' ELSE message_id END
                 WHERE session_id=?1 AND message_ordinal IN (2,3,5)",
                [id],
            )?;
        }
        tx.commit()?;
        let cut = match chat {
            TAIL | OWNER_END_GAP => Some(7),
            SEVERAL_GAPS => Some(1),
            _ => None,
        };
        store.save(
            &key,
            &Durable {
                cut,
                version: u64::from(cut.is_some()),
                newest_applied: u64::from(cut.is_some()),
                ..Durable::default()
            },
        )?;
        let tip = if chat == NO_TIP { size - 1 } else { size };
        let index: Vec<_> = (1..=tip)
            .map(|ordinal| crate::app_read::IndexRow {
                mid: if chat == OWNER_END_GAP && ordinal == 3 {
                    "gfixture.3".into()
                } else {
                    format!("s{ordinal}")
                },
                ordinal: ordinal as u64,
                at_ms: 1,
            })
            .collect();
        store.save_app_index(&key, &index, None)?;
        let mut summaries: Vec<_> = ranges
            .iter()
            .enumerate()
            .map(|(index, (first, last))| ValidatedCompartment {
                sequence: index as u64 + 1,
                start_message: *first,
                end_message: *last,
                start_message_id: format!("s{first}"),
                end_message_id: format!(
                    "s{}",
                    match chat {
                        ADJACENT_END if index == 1 => last - 1,
                        OWNER_END_GAP if index == 0 => last - 1,
                        // Keep the start exact but put the end beyond the one-entry allowance.
                        MISMATCHED_END => last - 2,
                        _ => *last,
                    }
                ),
                title: "fixture title".into(),
                content: "fixture summary".into(),
                p1: Some("fixture summary".into()),
                p2: None,
                p3: None,
                p4: None,
                importance: Some(70),
                episode_type: None,
            })
            .collect();
        if matches!(chat, DEAD_BOUNDARY | LIVE_BOUNDARY) {
            // Sequence 3 pins the facing edges of sequences 2 and 4.
            let (end, start) = if chat == DEAD_BOUNDARY {
                ("gone-end", "gone-start")
            } else {
                ("s8", "s1")
            };
            summaries[1].end_message_id = end.into();
            summaries[3].start_message_id = start.into();
        }
        db.append_compartments(harness, id, &summaries, 1)?;
        if chat == HELD {
            journal
                .change(|contents| {
                    contents.session_mut(&key.runner, harness, id).moving = Some(Moving {
                        cut: "fixture-cut".into(),
                        state: MovingState::Staged,
                    });
                })
                .map_err(|_| "could not write fixture journal")?;
        }
    }
    conn.execute("INSERT INTO tags(session_id,harness,message_id,type,tag_number,status) VALUES (?1,?2,'s1','text',1,'active')", params![LARGE.1,LARGE.0])?;
    crate::retire::tests::fixture_tests::seed_row(&conn, "notes", LARGE.1, LARGE.0, 1)?;
    conn.execute("INSERT INTO session_meta_chunks(session_id,column_name,chunk,body) VALUES (?1,'column','0',X'00'),(?1,'column','1',X'01')", [LARGE.1])?;
    conn.execute("INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES (?1,'fixture-agent','deleted',1)", [RETIRED.1])?;
    journal
        .change(|data| {
            for id in [
                "fixture-outgoing-new",
                "fixture-outgoing-repaired",
                RETIRED.1,
            ] {
                let harness = if id == RETIRED.1 { RETIRED.0 } else { "pi" };
                data.session_mut("thalamus-harness", harness, id).moving = Some(Moving {
                    cut: "fixture-freeze".into(),
                    state: MovingState::Frozen,
                });
            }
        })
        .map_err(|_| "could not write outgoing fixture journal")?;
    for id in ["fixture-outgoing-repaired", "fixture-outgoing-stale"] {
        conn.execute("INSERT INTO schema_migrations_meta(key,value) VALUES (?1,'{\"version\":1,\"cut\":\"stale\"}')",
            [crate::agent_data::outgoing::key("pi",id)])?;
    }
    let decisions = Connection::open(&sessions)?;
    let now = crate::app_read::now_ms();
    let retention = crate::store::VIEW_DECISION_RETENTION_MS;
    for (version, at_ms) in [
        (1, now.saturating_sub(retention * 2)),
        (2, now - retention / 2),
    ] {
        decisions.execute("INSERT INTO view_decisions(runner,harness,session,view_version,at_ms,record) VALUES ('thalamus-harness',?1,?2,?3,?4,'{}')",
            params![LARGE.0,LARGE.1,version,crate::store::bind_unsigned(at_ms)?])?;
    }
    drop(decisions);
    drop(conn);
    drop(db);
    drop(store);

    let pair = Pair {
        context,
        sessions,
        journal: Some(journal_path),
    };
    let chat = Chat {
        name: name(MOVING),
        messages: 6,
        runner: Ok("thalamus-harness".into()),
    };
    let coordinates = selection::coordinates(&pair, &chat)?;
    let work = SyntheticMove::new(&chat, &coordinates, "claude-code", 999, Control::None)?;
    let request = serde_json::from_slice(&work.body)?;
    let db = ContextDb::open_for_move(&pair.context)?;
    let store = Store::open_for_move(&pair.sessions)?;
    crate::move_in::tests::crash_after_phase("stage/ready");
    if move_in(db, &store, &Settings::default().into(), &request)
        .err()
        .is_none_or(|error| !error.contains("simulated process exit after commit"))
    {
        return Err("the fixture did not stop after committing the move fence".into());
    }
    Ok(pair)
}

fn from_fixture(pair: &Pair, scratch: &Path) -> Result<Pair> {
    selection::inputs(
        pair.context.to_str().unwrap(),
        pair.sessions.to_str().unwrap(),
        pair.journal.as_ref().and_then(|path| path.to_str()),
        scratch,
        scratch,
    )
}

fn rows_for<'a>(report: &'a Report, chat: (&str, &str)) -> impl Iterator<Item = &'a ReportRow> {
    let short = name(chat).short();
    report.rows.iter().filter(move |r| r.chat == short)
}

type Endpoints = (u64, u64, String, String);

fn summary_endpoints(pair: &Pair, harness: &str, chat: &str) -> Result<Vec<Endpoints>> {
    let db = read_db(&pair.context)?;
    let mut query = db.prepare(
        "SELECT start_message,end_message,start_message_id,end_message_id
         FROM compartments WHERE harness=?1 AND session_id=?2 ORDER BY sequence",
    )?;
    let endpoints = query.query_map(params![harness, chat], |r| {
        Ok((
            crate::store::read_unsigned(r, 0)?,
            crate::store::read_unsigned(r, 1)?,
            r.get(2)?,
            r.get(3)?,
        ))
    })?;
    Ok(endpoints.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn check_moved_endpoints(service: &Pair, request: &MoveRequest) -> Result<()> {
    // Both movers can agree on the wrong IDs. Derive the ordinary endpoint
    // mapping for every range from the transcript actually sent to them.
    let transcript: BTreeMap<_, _> = request
        .messages
        .as_ref()
        .unwrap()
        .iter()
        .map(|message| (message.entry.unwrap(), message.mid.as_str()))
        .collect();
    let expected: [Endpoints; BOUNDARY_RANGES.len()] = BOUNDARY_RANGES.map(|(start, end)| {
        (
            start,
            end,
            transcript[&start].into(),
            transcript[&end].into(),
        )
    });
    let target = &request.session;
    assert_eq!(
        summary_endpoints(service, &target.harness, &target.session)?,
        expected,
        "both healed boundaries and all exact boundaries must match the ordinary move"
    );
    Ok(())
}

fn outside_input(pair: &Pair, scratch: &Path) -> Result<Pair> {
    let outside = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../ARCHITECTURE.md")
        .canonicalize()?;
    selection::inputs(
        outside.to_str().unwrap(),
        pair.sessions.to_str().unwrap(),
        None,
        scratch,
        scratch,
    )
}

fn measure(pair: &Pair) -> Result<()> {
    let mut conn = crate::sqlite_checkpoint::open_context(&pair.context, Default::default())?;
    let first: i64 = conn.query_row("SELECT MAX(rowid) FROM message_history_fts", [], |r| {
        r.get(0)
    })?;
    for offset in (0..1_500_000).step_by(25_000) {
        let tx = conn.transaction()?;
        seed_other_search_chunk(&tx, 25_000, first, offset);
        tx.commit()?;
    }
    Ok(())
}

/// Time the move service on the generated rehearsal stores, with enough
/// indexed messages to measure the cost of reading unrelated chats.
#[test]
#[ignore = "measure index, move, and erase on a generated 1.5 million row search store"]
fn harness_switch_measure_search_store_operations() -> Result<()> {
    use cortexkit_role_compaction::{
        part::{Part, PartBody},
        read::{Entry, Role},
    };

    std::fs::create_dir_all(scratch_root())?;
    let scratch = scratch_root().canonicalize()?;
    let fixture = tempfile::tempdir_in(&scratch)?;
    let pair = populate_with_large(fixture.path(), 25_000)?;
    measure(&pair)?;

    let entry = |body: &str| {
        Entry::new(
            1,
            "measured-reply",
            Role::Assistant,
            1,
            vec![Part::new("p", PartBody::Text { text: body.into() })],
        )
    };
    let mut conn = crate::sqlite_checkpoint::open_context(&pair.context, Default::default())?;
    // The baseline and candidate use a completely mapped corpus. Seed the
    // cleanup result to measure steady state rather than one-time upkeep.
    conn.execute("INSERT INTO schema_migrations_meta(key,value) VALUES ('message_fts_rowid_cleanup_done','1')", [])?;
    crate::search::messages::index(
        &mut conn,
        "mock",
        "index-measurement",
        &[entry("short reply")],
    )?;
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM message_history_fts_docsize",
        [],
        |r| r.get(0),
    )?;
    println!("index corpus: {count} rows");
    drop(conn);
    {
        let meter = timing::Meter::for_path(&pair.context);
        let conn = crate::sqlite_checkpoint::open_context(&pair.context, Default::default())?;
        let mut conn = timing::attach_on_open(conn, &pair.context);
        let started = Instant::now();
        crate::search::messages::index(
            &mut conn,
            "mock",
            "index-measurement",
            &[entry("short reply now has more words")],
        )?;
        let (writes, hold) = meter.result();
        println!(
            "index elapsed_ms={:.3} writes={writes} held_ms={:.3}",
            millis(started.elapsed()),
            millis(hold)
        );
    }
    {
        let meter = timing::Meter::for_path(&pair.context);
        let conn = crate::sqlite_checkpoint::open_context(&pair.context, Default::default())?;
        let mut conn = timing::attach_on_open(conn, &pair.context);
        let started = Instant::now();
        crate::retire::delete::erase_chat(&mut conn, TAIL.1, TAIL.0.to_owned(), None)?;
        let (writes, hold) = meter.result();
        println!(
            "erase messages=24 elapsed_ms={:.3} writes={writes} longest_hold_ms={:.3}",
            millis(started.elapsed()),
            millis(hold)
        );
    }
    let output = tempfile::tempdir_in(&scratch)?;
    let report = run(
        from_fixture(&pair, &scratch)?,
        output.path(),
        Select::Chats(vec![name(CLAUDE), name(LARGE)]),
        targets(Some("pi"))?,
        Control::None,
        Level::Content,
    )?;
    assert_eq!(report.rows.len(), 2);
    for row in report.rows {
        assert_eq!(row.run["code"], "done", "{}: {:?}", row.chat, row.run);
        assert!([18, 25_000].contains(&row.messages));
    }
    Ok(())
}

/// Generate the same measurement corpus without requiring a source tree at
/// runtime, so the returned release test binary can exercise the operator path.
#[test]
#[ignore = "generate independent stores for the standalone rehearsal command"]
fn harness_switch_generate_measurement_copies() -> Result<()> {
    let scratch = operator_scratch()?;
    let folder = scratch.join("harness-switch-measure-input");
    std::fs::create_dir(&folder)?;
    let pair = populate(&folder)?;
    measure(&pair)?;
    println!("measurement copies: {}", folder.display());
    Ok(())
}

#[test]
fn harness_switch_rehearsal_explains_only_recorded_cut_disagreements() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let pair = populate(dir.path())?;
    let chat = Chat {
        name: name(SEVERAL_GAPS),
        messages: 9,
        runner: Ok("thalamus-harness".into()),
    };
    let coordinates = selection::coordinates(&pair, &chat)?;
    // The source cuts through 1, but the mover would cut through 7.
    // Entry 4 in that interval accounts for the one extra obstacle.
    assert!(placeholder(&pair, &chat, &coordinates, 2)?.is_none());
    for wrong_count in [1, 3] {
        assert_eq!(
            placeholder(&pair, &chat, &coordinates, wrong_count)
                .unwrap_err()
                .to_string(),
            "saved summary gaps disagree with move.check"
        );
    }
    Ok(())
}

#[test]
fn harness_switch_rehearsal_generated_stores_and_red_controls() -> Result<()> {
    std::fs::create_dir_all(scratch_root())?;
    let scratch = scratch_root().canonicalize()?;
    let fixture = tempfile::tempdir_in(&scratch)?;
    let pair = populate(fixture.path())?;
    let output = tempfile::tempdir_in(&scratch)?;
    if std::env::var("MC_SWITCH_FIXTURE_MEASURE").as_deref() == Ok("1") {
        measure(&pair)?;
        return run(
            from_fixture(&pair, &scratch)?,
            output.path(),
            Select::Chats(vec![name(LARGE)]),
            targets(Some("pi"))?,
            Control::None,
            Level::Content,
        )
        .map(|_| ());
    }
    // Let an operator run a single fault as a genuinely failing test, in
    // addition to asserting all four failures in the ordinary test run.
    if let Ok(red) = std::env::var("MC_SWITCH_FIXTURE_RED") {
        let control = match red.as_str() {
            "other" => Control::ExtraOtherRow,
            "moved" => Control::ChangedMovedRow,
            "outside" => return outside_input(&pair, &scratch).map(|_| ()),
            "missing" => Control::OmittedMessage,
            "posting" => Control::CorruptPosting,
            "document" => Control::ChangeDocument,
            "startup-prune-fresh" => Control::PruneFreshDecision,
            _ => return Err("unrecognized MC_SWITCH_FIXTURE_RED control".into()),
        };
        return run(
            from_fixture(&pair, &scratch)?,
            output.path(),
            Select::Chats(vec![name(LARGE)]),
            targets(Some("pi"))?,
            control,
            if matches!(control, Control::CorruptPosting | Control::ChangeDocument) {
                Level::Content
            } else {
                Level::Postings
            },
        )
        .map(|_| ());
    }
    let names = [
        LARGE,
        TAIL,
        CLAUDE,
        BROCA,
        HELD,
        RETIRED,
        MOVING,
        SEVERAL_GAPS,
        FIRST_WRAP,
        NO_ROWS,
        GAP,
        NO_TIP,
        ADJACENT_END,
        OWNER_END_GAP,
    ];
    let (chats, _) = selection::census(&pair)?;
    let pick = || {
        selection::picks(&chats, Select::Pick(1, 1207))
            .into_iter()
            .map(|chat| &chat.name)
            .collect::<Vec<_>>()
    };
    let selected = pick();
    assert_eq!(selected, pick());
    for largest in [LARGE, MISMATCHED_END, CLAUDE, BROCA] {
        assert!(selected.contains(&&name(largest)));
    }
    for unverifiable in [NO_ROWS, GAP, NO_TIP] {
        assert!(!selected.contains(&&name(unverifiable)));
    }
    let targets = targets(Some("pi,runner"))?;
    let before = Snapshot::read(&pair, Level::Postings, &[], false, "fixture before")?;
    let report = run(
        from_fixture(&pair, &scratch)?,
        output.path(),
        Select::Chats(names.into_iter().map(name).collect()),
        targets.clone(),
        Control::None,
        Level::Postings,
    )?;
    assert_eq!(report.startup, "unchanged");
    let startup = report.startup_maintenance.as_ref().unwrap();
    assert_eq!(startup.rows[0].removed, 1);
    assert_eq!(startup.rows[0].remaining, 1);
    assert_eq!(
        (
            startup.rows[1].inserted,
            startup.rows[1].updated,
            startup.rows[1].removed,
            startup.rows[1].remaining
        ),
        (1, 1, 1, 2)
    );
    assert!(startup.longest_hold_ms > 0.0);
    assert_eq!(report.census["pi"].adjacent_summary_end, 1);
    for chat in [
        LARGE,
        TAIL,
        CLAUDE,
        BROCA,
        FIRST_WRAP,
        ADJACENT_END,
        OWNER_END_GAP,
    ] {
        assert!(rows_for(&report, chat).next().is_some());
        for row in rows_for(&report, chat) {
            assert_eq!(
                row.comparison, "equal",
                "{} should move to {}",
                chat.1, row.target
            );
            assert_eq!(row.run["code"], "done");
            assert!(row.writes > 0);
        }
    }
    let adjacent = rows_for(&report, ADJACENT_END).next().unwrap();
    assert_eq!(adjacent.target, "runner");
    assert_eq!(adjacent.check["code"], "ok");
    assert_eq!(adjacent.wrap_up, "stored");
    assert_eq!(rows_for(&report, BROCA).next().unwrap().target, "pi");
    let tail = rows_for(&report, TAIL).next().unwrap();
    assert_eq!(tail.check["obstacles"][WRAPUP_REQUIRED], 16);
    assert_eq!(tail.wrap_up, "placeholder");
    let owner_gap = rows_for(&report, OWNER_END_GAP).next().unwrap();
    assert_eq!(owner_gap.check["obstacles"], json!({WRAPUP_REQUIRED: 2}));
    assert_eq!(owner_gap.check["hidden_unsummarized"], 1);
    assert_eq!(owner_gap.prepared_check["code"], "ok");
    assert_eq!(owner_gap.prepared_check["hidden_unsummarized"], 1);
    assert_eq!(owner_gap.wrap_up, "placeholder");
    let first_wrap = rows_for(&report, FIRST_WRAP).next().unwrap();
    assert_eq!(first_wrap.check["obstacles"][WRAPUP_REQUIRED], 7);
    assert_eq!(first_wrap.wrap_up, "placeholder");
    for (chat, answer) in [(HELD, "chat_held"), (RETIRED, "session_retired")] {
        let row = rows_for(&report, chat).next().unwrap();
        assert_eq!(row.check["code"], answer);
        assert!(row.run.is_null());
    }
    assert_eq!(
        rows_for(&report, MOVING).next().unwrap().check["obstacles"]["renumber_conflict"],
        1
    );
    assert_eq!(
        rows_for(&report, SEVERAL_GAPS).next().unwrap().comparison,
        "several_uncovered_ranges"
    );
    assert_eq!(
        report.census["pi"].skips,
        BTreeMap::from([
            ("gap", 1),
            ("no_rows", 1),
            ("several_uncovered_ranges", 1),
            ("tip_disagrees", 1)
        ])
    );

    for (control, expected) in [
        (
            Control::ExtraOtherRow,
            "other rows differ in context.session_projects",
        ),
        (
            Control::ChangedMovedRow,
            "moved rows differ in sessions.sessions",
        ),
        (
            Control::OmittedMessage,
            "synthetic list does not cover every stored message",
        ),
        (
            Control::CorruptPosting,
            "FTS integrity-check failed in context.message_history_fts:",
        ),
        (
            Control::ChangeDocument,
            "other rows differ in context.message_history_fts",
        ),
        (
            Control::PruneFreshDecision,
            "rows outside startup maintenance differ in sessions.view_decisions",
        ),
    ] {
        let result = run(
            from_fixture(&pair, &scratch)?,
            output.path(),
            Select::Chats(vec![name(LARGE)]),
            targets.clone(),
            control,
            if matches!(control, Control::CorruptPosting | Control::ChangeDocument) {
                Level::Content
            } else {
                Level::Postings
            },
        );
        let Err(error) = result else {
            panic!("red control was not detected: {expected}")
        };
        if control == Control::CorruptPosting {
            assert!(error.to_string().starts_with(expected), "{error}");
        } else {
            assert_eq!(error.to_string(), expected);
        }
        println!("red control: {error}");
    }
    let result = outside_input(&pair, &scratch);
    let Err(error) = result else {
        panic!("outside scratch guard accepted an input")
    };
    assert!(error.to_string().contains("not under"));
    println!("red control: input outside target/scratch refused");
    before.same_all(
        &Snapshot::read(&pair, Level::Postings, &[], false, "fixture after")?,
        Level::Postings,
    )?;
    assert!(!output.path().join("restart-copy").exists());
    Ok(())
}

#[test]
fn harness_switch_rehearsal_retries_refused_candidates_and_audits_first_start() -> Result<()> {
    std::fs::create_dir_all(scratch_root())?;
    let scratch = scratch_root().canonicalize()?;
    let fixture = tempfile::tempdir_in(&scratch)?;
    let input = populate(fixture.path())?;
    let output = tempfile::tempdir_in(&scratch)?;
    let first = input.copy_to(&output.path().join("first-start"))?;
    let clock = crate::app_read::now_ms();
    let (audit, second) = startup::rehearse_pair(first, Level::Content, clock)?;
    assert_eq!(audit.rows[0].removed, 1);
    assert_eq!(
        (
            audit.rows[1].inserted,
            audit.rows[1].updated,
            audit.rows[1].removed
        ),
        (1, 1, 1)
    );
    assert!(audit.longest_hold_ms > 0.0);
    second?;

    let absent = Pair {
        context: input.context.clone(),
        sessions: input.sessions.clone(),
        journal: None,
    }
    .copy_to(&output.path().join("start-without-journal"))?;
    let (audit, second) = startup::rehearse_pair(absent, Level::Content, clock)?;
    second?;
    assert!(!audit.journal_copy);
    assert_eq!(
        (
            audit.rows[1].inserted,
            audit.rows[1].updated,
            audit.rows[1].removed,
            audit.rows[1].remaining
        ),
        (0, 0, 2, 0)
    );

    let report = run(
        from_fixture(&input, &scratch)?,
        output.path(),
        Select::Pick(1, 1207),
        targets(Some("runner"))?,
        Control::None,
        Level::Content,
    )?;
    let first = rows_for(&report, MISMATCHED_END)
        .next()
        .expect("largest candidate was tried");
    assert_eq!(
        first.check["obstacles"]["ordinal_mismatch"], 1,
        "largest Pi candidate should be refused for its summary end"
    );
    assert_eq!(first.check["obstacles"][WRAPUP_REQUIRED], 117);
    assert!(first.run.is_null());
    assert!(first.prepared_check.is_null());
    assert_eq!(first.comparison, "not_run");
    let pi: Vec<_> = report
        .rows
        .iter()
        .filter(|row| row.harness == "pi")
        .collect();
    assert_eq!(pi.first().unwrap().chat, name(MISMATCHED_END).short());
    assert_eq!(pi.last().unwrap().comparison, "equal");
    assert!(pi.len() <= 10);
    assert_eq!(pi.iter().filter(|row| row.comparison == "equal").count(), 1);
    assert_eq!(report.refusals["pi"]["ordinal_mismatch"], 1);
    Ok(())
}

#[test]
fn harness_switch_rehearsal_compares_global_memory_citations() -> Result<()> {
    std::fs::create_dir_all(scratch_root())?;
    let scratch = scratch_root().canonicalize()?;
    let fixture = tempfile::tempdir_in(&scratch)?;
    let pair = populate(fixture.path())?;
    let output = tempfile::tempdir_in(&scratch)?;
    let citations = json!([
        {"session_id": format!("{}-other", LARGE.1), "source_compartment_start": 1, "source_compartment_end": 1},
        {"session_id": LARGE.1, "source_compartment_start": 1, "source_compartment_end": 1}
    ]);
    super::fts::open("context", &pair.context)?.execute(
        "INSERT INTO memories(level,owner_id,category,origin_category,content,normalized_hash,source_session_id,first_seen_at,created_at,updated_at,last_seen_at,metadata_json)
         VALUES ('global','self','swe:project-rules','PROJECT_RULES','Fixture citation',?1,NULL,1,1,1,1,?2)",
        params![
            CITING_MEMORY,
            json!({"source_candidate_provenance": citations.to_string()}).to_string()
        ],
    )?;

    let rehearse = |control| {
        run(
            from_fixture(&pair, &scratch)?,
            output.path(),
            Select::Chats(vec![name(LARGE)]),
            targets(Some("runner"))?,
            control,
            Level::Postings,
        )
    };
    let report = rehearse(Control::None)?;
    let moved = rows_for(&report, LARGE)
        .next()
        .expect("candidate was tried");
    assert_eq!(moved.run["code"], "done");
    assert_eq!(moved.comparison, "equal");

    let Err(error) = rehearse(Control::StaleMemoryCitation) else {
        panic!("the moved-row comparison accepted a stale memory citation");
    };
    assert_eq!(error.to_string(), "moved rows differ in context.memories");
    Ok(())
}

#[test]
fn harness_switch_rehearsal_heals_only_dead_summary_boundaries() -> Result<()> {
    std::fs::create_dir_all(scratch_root())?;
    let scratch = scratch_root().canonicalize()?;
    let fixture = tempfile::tempdir_in(&scratch)?;
    let pair = populate(fixture.path())?;
    let output = tempfile::tempdir_in(&scratch)?;

    for (chat, end, start) in [
        (DEAD_BOUNDARY, "gone-end", "gone-start"),
        (LIVE_BOUNDARY, "s8", "s1"),
    ] {
        let mut expected = BOUNDARY_RANGES
            .map(|(start, end)| (start, end, format!("s{start}"), format!("s{end}")));
        expected[1].3 = end.into();
        expected[3].2 = start.into();
        assert_eq!(summary_endpoints(&pair, chat.0, chat.1)?, expected);
    }
    let before = Snapshot::read(&pair, Level::Postings, &[], false, "fixture before")?;
    let report = run(
        from_fixture(&pair, &scratch)?,
        output.path(),
        Select::Chats(vec![name(DEAD_BOUNDARY), name(LIVE_BOUNDARY)]),
        targets(Some("runner"))?,
        Control::CheckFixtureEndpoints,
        Level::Postings,
    )?;

    let healed = rows_for(&report, DEAD_BOUNDARY)
        .next()
        .expect("the dead-boundary candidate must be tried");
    assert_eq!(
        healed.check,
        json!({"code":"ok", "summaries":BOUNDARY_RANGES.len(), "messages":BOUNDARY_MESSAGES, "hidden_unsummarized":0}),
        "the dead-boundary candidate must pass move.check"
    );
    assert_eq!(healed.run["code"], "done");
    assert_eq!(healed.wrap_up, "stored");
    assert_eq!(healed.comparison, "equal");
    assert_eq!(report.startup, "unchanged");

    let refused = rows_for(&report, LIVE_BOUNDARY)
        .next()
        .expect("the live-boundary candidate must be tried");
    assert_eq!(
        refused.check,
        json!({"code":"obstacles", "obstacles":{"ordinal_mismatch":2}, "hidden_unsummarized":0}),
        "the live-boundary candidate must refuse IDs present at other ordinals"
    );
    assert!(refused.prepared_check.is_null());
    assert!(refused.run.is_null());
    assert_eq!(refused.comparison, "not_run");
    assert_eq!(refused.writes, 0);
    assert!(refused.service_scan.is_some());
    assert!(refused.reference_scan.is_none());
    assert_eq!(report.refusals["opencode2"]["ordinal_mismatch"], 1);
    assert_eq!(report.census["opencode2"].dead_boundary, 1);
    before.same_all(
        &Snapshot::read(&pair, Level::Postings, &[], false, "fixture after")?,
        Level::Postings,
    )?;
    Ok(())
}
