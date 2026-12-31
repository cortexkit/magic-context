//! The schema guard: every table and every column of both stores is named
//! in `testdata/retire-schema-inventory.txt` with what a retire does to it,
//! so a new table or column fails here until someone decides. The
//! independent review's four shapes that slipped past the earlier guard are
//! tests of it.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;

use super::fixture_tests::store;
use crate::retire::tables::{ImportAction, DELETED, IMPORT_SCRUB, KEPT};

const INVENTORY: &str = include_str!("../../testdata/retire-schema-inventory.txt");

/// What a retire does to a table's rows.
const DISPOSITIONS: &[&str] = &[
    // The chat's rows go.
    "deleted",
    // Rows stay; the chat's text in named columns, or the chat's entries,
    // go (other chats' records, sharing copies, rescore records).
    "cleared",
    // Rows stay as the project's property or bookkeeping.
    "kept",
    // The retire's own records (session_agent, retire_chats, retire_refs).
    "own",
    // Holds nothing of any chat.
    "unrelated",
];

/// A column name that refers to a chat or something only a chat has.
fn refers_to_a_chat(column: &str) -> bool {
    matches!(
        column,
        "session"
            | "harness"
            | "compartment_id"
            | "publication_id"
            | "fact_id"
            | "block_id"
            | "message_id"
            | "message_ordinal"
            | "tag_id"
    ) || column.ends_with("session_id")
        || column.ends_with("_session")
        || column.ends_with("_sessions")
}

/// Every table of a store with its sorted columns and the tables its
/// foreign keys name.
fn schema(conn: &Connection) -> BTreeMap<String, (Vec<String>, BTreeSet<String>)> {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    tables
        .into_iter()
        .map(|table| {
            let mut columns: Vec<String> = conn
                // Generated and hidden columns count too.
                .prepare("SELECT name FROM pragma_table_xinfo(?1)")
                .unwrap()
                .query_map([&table], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            columns.sort();
            let references: BTreeSet<String> = conn
                .prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")
                .unwrap()
                .query_map([&table], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (table, (columns, references))
        })
        .collect()
}

struct Line {
    disposition: String,
    columns: Vec<String>,
    reason: String,
}

/// `store table disposition col1,col2,... reason...`, one table per line.
fn inventory(text: &str) -> BTreeMap<(String, String), Line> {
    text.lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut parts = line.splitn(5, ' ');
            let mut next = || parts.next().unwrap_or_default().to_owned();
            let (store, table, disposition, columns, reason) =
                (next(), next(), next(), next(), next());
            (
                (store, table),
                Line {
                    disposition,
                    columns: columns
                        .split(',')
                        .filter(|c| !c.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    reason,
                },
            )
        })
        .collect()
}

/// The keys of the inventory's historic section: a store may lack them.
fn historic(text: &str) -> BTreeSet<(String, String)> {
    inventory(
        text.split_once(crate::retire::decide::HISTORIC_HEADER)
            .map_or("", |(_, historic)| historic),
    )
    .into_keys()
    .collect()
}

/// Every way the stores' schema and the inventory disagree. A table of the
/// historic section is checked when the store has it and may be absent.
fn check(stores: &[(&str, &Connection)], text: &str) -> Vec<String> {
    let listed = inventory(text);
    let historic = historic(text);
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for (name, conn) in stores {
        let schema = schema(conn);
        let disposition = |table: &str| {
            listed
                .get(&((*name).to_owned(), table.to_owned()))
                .map(|line| line.disposition.as_str())
        };
        for (table, (columns, references)) in &schema {
            let key = ((*name).to_owned(), table.clone());
            seen.insert(key.clone());
            let Some(line) = listed.get(&key) else {
                problems.push(format!("{name}.{table}: not named in the inventory"));
                continue;
            };
            if !DISPOSITIONS.contains(&line.disposition.as_str()) {
                problems.push(format!(
                    "{name}.{table}: unknown disposition {}",
                    line.disposition
                ));
            }
            if line.reason.trim().is_empty() {
                problems.push(format!("{name}.{table}: no reason"));
            }
            if &line.columns != columns {
                let added: Vec<&String> = columns
                    .iter()
                    .filter(|c| !line.columns.contains(c))
                    .collect();
                let gone: Vec<&String> = line
                    .columns
                    .iter()
                    .filter(|c| !columns.contains(c))
                    .collect();
                problems.push(format!(
                    "{name}.{table}: columns not named {added:?}, named but gone {gone:?}"
                ));
            }
            if *name == "context" {
                let expected = if DELETED.iter().any(|t| t.name == table) {
                    Some("deleted")
                } else if IMPORT_SCRUB.iter().any(|t| t.table == table) {
                    Some("cleared")
                } else if KEPT.iter().any(|t| t.name == table) {
                    Some("kept")
                } else {
                    None
                };
                if let Some(expected) = expected {
                    if line.disposition != expected {
                        problems.push(format!("{name}.{table}: the retire's lists say {expected}"));
                    }
                }
            }
            if line.disposition == "unrelated" {
                for column in columns.iter().filter(|c| refers_to_a_chat(c)) {
                    problems.push(format!(
                        "{name}.{table}.{column}: refers to a chat, so the table is not unrelated"
                    ));
                }
                for target in references {
                    if matches!(disposition(target), Some("deleted" | "cleared" | "own")) {
                        problems.push(format!(
                            "{name}.{table}: refers to {target}, whose rows a retire changes"
                        ));
                    }
                }
            }
        }
    }
    for key in listed.keys() {
        if !seen.contains(key) && !historic.contains(key) {
            problems.push(format!(
                "{}.{}: named in the inventory but not in the schema",
                key.0, key.1
            ));
        }
    }
    problems
}

fn stores(dir: &std::path::Path) -> (Connection, Connection) {
    let context = store(dir);
    drop(crate::store::Store::open(&dir.join("sessions.db")).unwrap());
    let sessions = Connection::open(dir.join("sessions.db")).unwrap();
    (context, sessions)
}

#[test]
fn chat_import_rows_are_written_only_by_the_engine_and_retirement() {
    let listed = inventory(INVENTORY);
    let chat_tables = ["mc_import_records", "mc_import_replies"];
    for table in chat_tables {
        let line = &listed[&("context".into(), table.into())];
        assert_eq!(line.disposition, "cleared");
        let scrub = IMPORT_SCRUB
            .iter()
            .find(|step| step.table == table)
            .unwrap();
        if let ImportAction::Tombstone { payload } = scrub.action {
            let retained = [
                "source_harness",
                "source_session",
                "destination_runner",
                "destination_harness",
                "destination_session",
                "state",
            ];
            let mut covered: Vec<&str> = retained
                .into_iter()
                .chain(payload.iter().copied())
                .collect();
            covered.sort_unstable();
            assert_eq!(covered, line.columns);
        }
    }
    let write_verb = regex::Regex::new(r"(?i)\b(insert|update|delete|replace)\b").unwrap();
    for (name, file) in crate::embedded_text_tests::shipped_rust_sources() {
        let text = crate::embedded_text_tests::source_text(&file);
        for table in chat_tables {
            // A new writer has to share the same destination key and be
            // covered by the retirement test before it can store chat text.
            let allowed = match (name.as_str(), table) {
                ("import/tables.rs", _) => 3,
                ("import/records.rs", "mc_import_records") => 11,
                ("import/records.rs", "mc_import_replies") => 2,
                ("import_holds.rs", "mc_import_records") => {
                    assert!(text.contains(
                        "SELECT 1 FROM mc_import_records WHERE state IN ('finishing','in_progress')"
                    ));
                    1
                }
                ("retire/tables.rs", _) => 1,
                ("retire/delete.rs", _) => {
                    assert!(text.contains("scrub_import(conn, session, &mut removed)?;"));
                    assert!(text.contains("for step in IMPORT_SCRUB"));
                    0
                }
                ("import/scan.rs", "mc_import_records") => {
                    assert!(text.contains(concat!(
                        "\"SELECT state, agent_id, session_ref, completed_at_ms, {closed}, {deleted}\n",
                        "             FROM mc_import_records\n",
                        "             WHERE source_harness = ?1 AND source_session = ?2\"",
                    )));
                    assert!(text.contains(
                        "let closed = crate::retire::rows::closed_sql(\"destination_session\");"
                    ));
                    1
                }
                ("import/check.rs", "mc_import_records") => {
                    assert!(text.contains(concat!(
                        "\"SELECT state, import_id, agent_id, session_ref, {deleted}\n",
                        "             FROM mc_import_records\n",
                        "             WHERE source_harness = ?1 AND source_session = ?2\"",
                    )));
                    1
                }
                ("app_read/project_removal/inventory.rs", _) => {
                    // The project review reads the destination chat's item
                    // identities and revisions. It cannot change the import
                    // record or publish the payload it hashes.
                    assert!(text.contains(concat!(
                        "\"mc_import_records\",\n",
                        "            chat_pair(\"r.destination_harness\", \"r.destination_session\"),"
                    )));
                    assert!(text
                        .contains("(\"mc_import_replies\", chat_id(\"r.destination_session\"))"));
                    assert!(text.contains("SELECT {select} FROM {table} r WHERE {condition}"));
                    1
                }
                ("restore/keep/plan.rs", "mc_import_records") => {
                    // It only collects the names of the chats that a restore
                    // may keep.
                    assert!(text.contains(
                        "SELECT destination_harness, destination_session FROM mc_import_records WHERE state = 'done'"
                    ));
                    1
                }
                ("restore/keep/context.rs", _) => {
                    // A restore copies the finished imports of the chats it
                    // keeps, from the store it takes over into its own copy
                    // before the module serves. A chat that was deleted
                    // since brings none along.
                    assert!(text.contains(
                        "WHERE destination_harness = ?1 AND destination_session = ?2 AND state = 'done'"
                    ));
                    assert!(text.contains(
                        "AND r.destination_harness = ?1 AND r.destination_session = ?2)"
                    ));
                    if table == "mc_import_records" {
                        4
                    } else {
                        3
                    }
                }
                ("context_migrations.rs", "mc_import_records") => {
                    // Offline schema-115 rollback: with the module stopped it
                    // reads the four import tables to decide whether rollback
                    // may run, then drops them.
                    assert!(text.contains("const IMPORT_TABLES_115"));
                    assert!(text.contains("\"mc_import_decisions\""));
                    assert!(text.contains("\"mc_import_origins\""));
                    assert!(text.contains("DROP TABLE {table}"));
                    assert!(text.contains(
                        "SELECT source_harness, source_session, state FROM mc_import_records"
                    ));
                    assert!(text.contains("SELECT EXISTS(SELECT 1 FROM {table})"));
                    assert!(text.contains("crate::serving_lock::try_acquire"));
                    2
                }
                ("context_migrations.rs", "mc_import_replies") => {
                    // Same offline rollback: the replies table is read only
                    // through the shared four-table list, then dropped with it.
                    assert!(text.contains("const IMPORT_TABLES_115"));
                    assert!(text.contains("\"mc_import_decisions\""));
                    assert!(text.contains("\"mc_import_origins\""));
                    assert!(text.contains("DROP TABLE {table}"));
                    assert!(text.contains("SELECT EXISTS(SELECT 1 FROM {table})"));
                    assert!(text.contains("crate::serving_lock::try_acquire"));
                    1
                }
                _ => 0,
            };
            if matches!(
                name.as_str(),
                "import/scan.rs"
                    | "import/check.rs"
                    | "import_holds.rs"
                    | "app_read/project_removal/inventory.rs"
            ) && allowed == 1
            {
                for verb in write_verb.find_iter(&text) {
                    // A Rust collection method, such as `.insert(...)`,
                    // is not a SQL write verb.
                    assert!(
                        text[..verb.start()].ends_with('.') && text[verb.end()..].starts_with('('),
                        "{name} must not write import records: {}",
                        verb.as_str()
                    );
                }
            }
            let count = text.matches(table).count();
            assert_eq!(
                count, allowed,
                "classify {table} for retirement before using it in {name}"
            );
        }
    }
}

#[test]
fn retire_scrubs_chat_import_replies_and_finishing_state_but_keeps_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let (mut context, _) = stores(dir.path());
    context.execute_batch("INSERT INTO mc_import_records(source_harness,source_session,
        destination_harness,destination_session,destination_runner,state,import_id,agent_id,session_ref,list_checksum,
        request_digest,durable,reply,completed_at_ms) VALUES
         ('opencode2','copied','pi','destination','runner','done','key','agent','opaque','sum',NULL,NULL,NULL,12),
         ('pi','copying','pi','destination','runner','finishing','key','agent','opaque','sum','digest',x'AB',x'CD',NULL),
         ('pi','pending','pi','destination','runner','in_progress','key','agent','opaque','sum',NULL,NULL,NULL,NULL),
         ('pi','tombstoned','pi','destination','runner','retired','key','agent','opaque','sum','digest',x'AB',x'CD',13),
         ('pi','destination','pi','another','runner','done','key','other-agent','other-ref','sum',NULL,NULL,NULL,14);
       INSERT INTO mc_import_replies(op,import_id,key_scope,key_session,destination_session,request_digest,reply) VALUES
         ('import.run','key','opencode2','copied','destination','digest',x'CD'),
         ('import.run','key','pi','destination','another','digest',x'AB'),
         ('import.project','key','project','',NULL,'digest',x'EF');").unwrap();
    crate::retire::delete::delete_session(
        &mut context,
        crate::retire::delete::Target {
            session: "destination",
            agent: "agent",
        },
    )
    .unwrap();
    let retained: Vec<(String, String, bool)> = context
        .prepare(
            "SELECT source_session, state, agent_id IS NULL AND session_ref IS NULL
         AND import_id IS NULL AND request_digest IS NULL AND list_checksum IS NULL
         AND durable IS NULL AND reply IS NULL AND completed_at_ms IS NULL
         FROM mc_import_records ORDER BY source_session",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        retained,
        vec![
            ("copied".into(), "retired".into(), true),
            ("copying".into(), "retired".into(), true),
            ("destination".into(), "done".into(), false),
            ("pending".into(), "retired".into(), true),
            ("tombstoned".into(), "retired".into(), true),
        ]
    );
    assert_eq!(
        context
            .prepare("SELECT op, hex(reply) FROM mc_import_replies ORDER BY op")
            .unwrap()
            .query_map([], |row| Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?
            )))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap(),
        [
            ("import.project".into(), "EF".into()),
            ("import.run".into(), "AB".into())
        ]
    );
}

/// Fails when a table or column of either store is not named in the
/// inventory with what a retire does to it, or is named wrongly.
#[test]
fn every_table_and_column_of_both_stores_is_named_with_what_a_retire_does_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    if let Some(out) = std::env::var_os("MC_REGENERATE_RETIRE_INVENTORY") {
        std::fs::write(
            out,
            regenerate(&[("context", &context), ("sessions", &sessions)]),
        )
        .unwrap();
    }
    let problems = check(&[("context", &context), ("sessions", &sessions)], INVENTORY);
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The shapes earlier guards missed, each caught: the first review's four
/// and the second review's generated column, which `table_info` hides.
#[test]
fn the_shapes_earlier_guards_missed_are_caught() {
    let shapes: [(&str, &str, &str); 5] = [
        (
            "a table keyed by a column named session",
            "CREATE TABLE chat_transcript_cache (session TEXT, body TEXT)",
            "context chat_transcript_cache unrelated body,session a cache",
        ),
        (
            "a table naming a summary by compartment_id with no foreign key",
            "CREATE TABLE summary_quotes (compartment_id INTEGER, quote TEXT)",
            "context summary_quotes unrelated compartment_id,quote quotes",
        ),
        (
            "a new column on a kept table",
            "ALTER TABLE memory_classification_items ADD COLUMN raw_turn_text TEXT",
            "",
        ),
        (
            "a generated column on a kept table",
            "ALTER TABLE memory_classification_items ADD COLUMN excerpt_copy TEXT
                 GENERATED ALWAYS AS (excerpt) VIRTUAL",
            "",
        ),
        (
            "a table with a foreign key to summaries",
            "CREATE TABLE compartment_notes (id INTEGER PRIMARY KEY, target INTEGER REFERENCES compartments(id), note TEXT)",
            "context compartment_notes unrelated id,note,target notes",
        ),
    ];
    for (what, sql, listing) in shapes {
        let dir = tempfile::tempdir().unwrap();
        let (context, sessions) = stores(dir.path());
        context.execute_batch(sql).unwrap();
        // Not named at all.
        let problems = check(&[("context", &context), ("sessions", &sessions)], INVENTORY);
        assert!(!problems.is_empty(), "{what}: not caught");
        // Named as holding nothing of a chat, which it does.
        if !listing.is_empty() {
            let text = format!("{INVENTORY}\n{listing}\n");
            let problems = check(&[("context", &context), ("sessions", &sessions)], &text);
            assert!(!problems.is_empty(), "{what}: caught only while unnamed");
        }
    }
}

/// Every table a retire deletes rows from is in the fence's one list, so
/// its trigger is created with the first `deleting` chat and a late write
/// of a chat being deleted is dropped (the full-text table, a virtual
/// table, is fenced by its writer instead). A fresh store has no fence; a
/// created one has every trigger; a dropped one has none.
#[test]
fn every_table_a_retire_deletes_from_is_in_the_fences_one_list() {
    use crate::context_migrations::retire_114::{
        create_fence, drop_fence, missing_fence, triggers,
    };
    let dir = tempfile::tempdir().unwrap();
    let (context, _) = stores(dir.path());
    let listed = triggers();
    // The full-text index can't carry a trigger, and the historic leftover
    // tables have no writer on this line (a test scans the source for one),
    // so nothing can write them while a chat is being deleted.
    let historic = crate::retire::decide::historic_tables();
    for table in DELETED
        .iter()
        .filter(|t| t.name != "message_history_fts" && !historic.contains(t.name))
    {
        assert!(
            listed.contains(&crate::context_migrations::retire_114::fence_trigger(
                table.name
            )),
            "{} is not in the fence's list",
            table.name
        );
    }
    assert_eq!(missing_fence(&context).unwrap(), listed);
    create_fence(&context).unwrap();
    assert!(missing_fence(&context).unwrap().is_empty());
    // Creating it again is harmless.
    create_fence(&context).unwrap();
    drop_fence(&context).unwrap();
    assert_eq!(missing_fence(&context).unwrap(), listed);
}

/// The inventory as the lists in `retire/tables.rs` and the stores'
/// schema give it, for a person to review when the schema changes.
fn regenerate(stores: &[(&str, &Connection)]) -> String {
    const SPECIAL: &[(&str, &str, &str)] = &[
        ("context", "session_agent", "own|the agent each chat was stamped for at its Setup; ids only"),
        ("context", "retire_chats", "own|what a retire decided for a chat id; ids and a reason only"),
        ("context", "retire_refs", "own|moved chats a retired agent's list names that hold nothing here; refs only"),
        ("context", "replica_outbox", "cleared|a sent change of a deleted observation loses its snapshot; tombstones stay"),
        ("context", "replica_passed", "cleared|an arrival passed over for a deleted observation goes"),
        ("context", "rescore_snapshots", "cleared|loses the chat's entries; goes when it named only the chat"),
        ("context", "rescore_jobs", "cleared|goes with a snapshot that named only the chat"),
        ("context", "rescore_batches", "cleared|goes with a snapshot that named only the chat"),
        ("context", "rescore_attempts", "cleared|an admitted attempt for the chat's batch loses its reasons"),
        ("context", "rescore_items", "cleared|the chat's items go"),
        ("context", "memory_history", "cleared|the quotes a revision kept from a deleted chat as evidence lose their words and the text around them; the record stays"),
        ("context", "memory_journal", "cleared|the quotes a decision kept from a deleted chat as evidence lose their words and the text around them; the record stays"),
        ("context", "schema_migrations_meta", "cleared|key families are classified in retire::metadata; chat-owned metadata goes, cross-computer install receipts stay, and unknown families are reported"),
        ("context", "memory_clause_evidence", "unrelated|copies of earlier clause evidence; no writer creates it from chat text, and a retire reports any it finds"),
        ("context", "attribution_facts", "kept|ids for the spend record, no chat text"),
        ("context", "message_history_orphan_sweep", "kept|a global sweep cursor, no chat text"),
        ("context", "message_time_backfill_state", "kept|a global backfill cursor, no chat text"),
        ("context", "project_removal_reviews", "unrelated|keeps project review item identities and revisions, not chat text"),
        ("context", "project_removal_groups", "unrelated|keeps progress for project removals, not chat text"),
        ("context", "project_removal_chats", "own|keeps the erase decision by chat id so a started erase can resume"),
        ("context", "project_removal_tombstones", "unrelated|keeps removal digests and shared identities, not chat text"),
        ("context", "shared_carried", "kept|sealed incoming mail; the message id identifies a hub publication, not a chat message"),
        ("context", "shared_change_over", "unrelated|conversion cursors and coverage proof, no chat text"),
        ("context", "shared_changes", "unrelated|notes of local edits hold ids and writer metadata, not bodies"),
        ("context", "shared_conversion_skipped", "unrelated|skipped row identities and fixed reasons, no chat text"),
        ("context", "shared_mailbox_log", "unrelated|message sizes and positions, no chat text"),
        ("context", "shared_receipts", "unrelated|digests of opened mail, no chat text"),
        ("context", "shared_rows", "cleared|retirement replaces deleted observations and deleted agent memories with tombstones; surviving project property stays"),
        ("context", "shared_state", "unrelated|mailbox positions and shared-file metadata, no chat text"),
        ("sessions", "state_texts", "deleted|a text no remaining chat refers to goes with the chat"),
        ("context", "message_history_fts_content", "deleted|the full-text index of message_history_fts; FTS5 removes the chat's entries when its rows go"),
        ("context", "message_history_fts_data", "deleted|the full-text index of message_history_fts; FTS5 removes the chat's entries when its rows go"),
        ("context", "message_history_fts_idx", "deleted|the full-text index of message_history_fts; FTS5 removes the chat's entries when its rows go"),
        ("context", "message_history_fts_docsize", "deleted|the full-text index of message_history_fts; FTS5 removes the chat's entries when its rows go"),
        ("context", "message_history_fts_config", "unrelated|the message index's settings"),
        ("context", "compartments_fts", "deleted|summary word rows removed by the compartments delete trigger"),
        ("context", "compartments_fts_data", "deleted|the summary word index's segments, with the deleted summary's entries removed"),
        ("context", "compartments_fts_idx", "deleted|the summary word index's segments, with the deleted summary's entries removed"),
        ("context", "compartments_fts_docsize", "deleted|one row per indexed summary, removed with the summary"),
        ("context", "compartments_fts_config", "unrelated|the summary word index's settings"),
        ("sessions", "owner_command_answers", "unrelated|answers to owner commands, not keyed by a chat"),
    ];
    let mut out = String::from(
        "# Every table of context.db and sessions.db, with what a retire does to it.\n\
         # store table disposition columns reason\n\
         # Regenerate with MC_REGENERATE_RETIRE_INVENTORY=<path>, then review every change.\n",
    );
    for (name, conn) in stores {
        for (table, (columns, _)) in schema(conn) {
            let special = SPECIAL.iter().find(|(s, t, _)| s == name && *t == table);
            let (disposition, reason) = if let Some((_, _, value)) = special {
                let (d, r) = value.split_once('|').unwrap();
                (d.to_owned(), r.to_owned())
            } else if let Some(t) = DELETED
                .iter()
                .find(|t| t.name == table)
                .filter(|_| *name == "context")
            {
                ("deleted".into(), t.reason.to_owned())
            } else if let Some(t) = KEPT
                .iter()
                .find(|t| t.name == table)
                .filter(|_| *name == "context")
            {
                ("kept".into(), t.reason.to_owned())
            } else if *name == "context"
                && (table.starts_with("memories_fts") || table.starts_with("primers_fts"))
            {
                (
                    "kept".into(),
                    format!(
                        "the full-text index of kept {}",
                        if table.starts_with("memories") {
                            "memories"
                        } else {
                            "primers"
                        }
                    ),
                )
            } else if *name == "sessions"
                && ["runner", "harness", "session"]
                    .iter()
                    .all(|c| columns.iter().any(|x| x == c))
            {
                ("deleted".into(), "the chat's state, cleared with it".into())
            } else {
                ("unrelated".into(), "holds nothing of a chat".into())
            };
            out.push_str(&format!(
                "{name} {table} {disposition} {} {reason}\n",
                columns.join(",")
            ));
        }
    }
    // The historic section is not in a fresh store: it is kept as written.
    if let Some((_, historic)) = INVENTORY.split_once(crate::retire::decide::HISTORIC_HEADER) {
        out.push_str(crate::retire::decide::HISTORIC_HEADER);
        out.push_str(historic);
    }
    out
}

/// The fence's triggers with their tables, as the upgrade rehearsal reads
/// them (`scripts/lib/upgrade-schema.ts`). Regenerate with
/// `MC_REGENERATE_RETIRE_FENCE=<path>` and review the change.
#[test]
fn the_pinned_list_of_fence_triggers_matches_the_fence() {
    let list = crate::context_migrations::retire_114::triggers_with_tables();
    let text = serde_json::to_string_pretty(&list).unwrap() + "\n";
    if let Some(out) = std::env::var_os("MC_REGENERATE_RETIRE_FENCE") {
        std::fs::write(out, &text).unwrap();
    }
    assert_eq!(
        include_str!("../../testdata/retire-fence-triggers.json"),
        text
    );
    // And every listed trigger is one the fence creates on that table.
    let dir = tempfile::tempdir().unwrap();
    let (context, _) = stores(dir.path());
    crate::context_migrations::retire_114::create_fence(&context).unwrap();
    let created: Vec<(String, String)> = context
        .prepare("SELECT name, tbl_name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'retire_fence_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(created, list);
}

/// A store that carries every historic leftover table passes the guard as
/// a fresh one does: the historic section names them, columns and all.
#[test]
fn a_store_with_every_historic_table_passes_the_guard() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    super::fixture_tests::add_legacy_tables(&context);
    let problems = check(&[("context", &context), ("sessions", &sessions)], INVENTORY);
    assert!(problems.is_empty(), "{problems:#?}");
    assert!(crate::retire::decide::unknown_tables(&context)
        .unwrap()
        .is_empty());
}

/// A store built the way a 0.49 user's store is (the released plugin's
/// schema, version 95) and taken through this build's migrations holds only
/// tables the inventory names, so a retire there is not stopped by
/// `store_not_known`. It prints what the upgrade leaves beyond a fresh store.
#[test]
fn a_store_upgraded_from_the_released_plugin_schema_holds_only_tables_the_inventory_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            &include_str!("../../testdata/context-schema-95.sql").replace(":applied_at", "0"),
        )
        .unwrap();
    crate::context_migrations::catch_up_tests::catch_up_fixture(&path);
    drop(crate::context_db::ContextDb::open(&path).unwrap());
    let upgraded = Connection::open(&path).unwrap();
    assert_eq!(
        crate::context_db::live_schema_version(&upgraded).unwrap(),
        i64::from(crate::context_db::SCHEMA_VERSION)
    );
    let tables = |conn: &Connection| -> BTreeSet<String> {
        conn.prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh = tables(&store(fresh_dir.path()));
    let upgraded_tables = tables(&upgraded);
    eprintln!(
        "upgraded from 95, beyond a fresh store: {:?}; in a fresh store only: {:?}",
        upgraded_tables.difference(&fresh).collect::<Vec<_>>(),
        fresh.difference(&upgraded_tables).collect::<Vec<_>>()
    );
    assert_eq!(
        crate::retire::decide::unknown_tables(&upgraded).unwrap(),
        Vec::<String>::new()
    );
}

/// A store may have either generation of memory capture triggers.
fn trigger_inventory(stores: &[(&str, &Connection)]) -> String {
    let mut out = String::from(
        "# Every trigger of this build, including both generations of memory capture.\n\
         # store trigger table\n\
         # Regenerate with MC_REGENERATE_RETIRE_TRIGGERS=<path>, then review every change.\n",
    );
    let mut found = BTreeSet::new();
    for (name, conn) in stores {
        let triggers: Vec<(String, String)> = conn
            .prepare("SELECT name, tbl_name FROM main.sqlite_schema WHERE type = 'trigger' ORDER BY name, tbl_name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (trigger, table) in triggers {
            found.insert((*name, trigger, table));
        }
    }
    for (name, trigger, table) in found {
        out.push_str(&format!("{name} {trigger} {table}\n"));
    }
    out
}

/// Check both legacy and converted stores: retirement refuses any trigger
/// that is not listed. The fence's temporary triggers are checked separately.
#[test]
fn every_trigger_of_both_stores_is_in_the_trigger_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let (context, sessions) = stores(dir.path());
    let converted_dir = tempfile::tempdir().unwrap();
    let converted =
        crate::context_db::ContextDb::create_for_tests(&converted_dir.path().join("mc.db"))
            .unwrap();
    use mc_db::shared_store::change_over::{begin, OldStream};
    begin(
        &converted,
        OldStream {
            last_seq: 0,
            gap: true,
        },
    )
    .unwrap();
    let generated = converted.with_connection(|conn| {
        assert!(crate::retire::decide::unknown_triggers_in(conn, "context")
            .unwrap()
            .is_empty());
        trigger_inventory(&[
            ("context", &context),
            ("context", conn),
            ("sessions", &sessions),
        ])
    });
    if let Some(out) = std::env::var_os("MC_REGENERATE_RETIRE_TRIGGERS") {
        std::fs::write(out, &generated).unwrap();
    }
    assert_eq!(
        crate::retire::decide::TRIGGER_INVENTORY,
        generated,
        "the trigger inventory is stale; regenerate it with MC_REGENERATE_RETIRE_TRIGGERS=<path>"
    );
    assert!(
        crate::retire::decide::unknown_triggers_in(&context, "context")
            .unwrap()
            .is_empty()
    );
    assert!(
        crate::retire::decide::unknown_triggers_in(&sessions, "sessions")
            .unwrap()
            .is_empty()
    );
    // The fence, once raised, is known too, and none of its names is one a
    // migration creates.
    crate::context_migrations::retire_114::create_fence(&context).unwrap();
    assert!(
        crate::retire::decide::unknown_triggers_in(&context, "context")
            .unwrap()
            .is_empty()
    );
    for (trigger, _) in crate::context_migrations::retire_114::triggers_with_tables() {
        assert!(
            !generated.contains(&format!(" {trigger} ")),
            "{trigger} is both a fence trigger and a migration's"
        );
    }
}
