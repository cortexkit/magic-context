use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::storage_name::*;

fn store() -> Connection {
    crate::context_db::ContextDb::fresh_in_memory()
}

/// Move the chat `from` to `to` the way a switch does: its new name takes
/// over whatever name its rows are stored under.
pub(crate) fn switch(conn: &Connection, from: (&str, &str), to: (&str, &str)) {
    let storage = storage_of(conn, from.0, from.1).unwrap().unwrap();
    clear(conn, from).unwrap();
    set(conn, to, &storage).unwrap();
}

#[test]
fn a_chat_keeps_its_first_name_through_every_switch_and_back() {
    let conn = store();
    let pi = ("pi", "a");
    let broca = ("broca", "b");
    let omp = ("oh-my-pi", "c");
    let own = StorageName::own("pi", "a");
    assert_eq!(storage_of(&conn, "pi", "a").unwrap(), Some(own.clone()));
    assert_eq!(
        current_of(&conn, "pi", "a").unwrap(),
        ("pi".into(), "a".into())
    );

    switch(&conn, pi, broca);
    for (at, left) in [(broca, vec![pi]), (omp, vec![pi, broca])] {
        if at == omp {
            switch(&conn, broca, omp);
        }
        let stored = storage_of(&conn, at.0, at.1).unwrap().unwrap();
        assert_eq!((stored.harness(), stored.session()), pi);
        assert_eq!(stored.chat(), at.1);
        assert_eq!(
            current_of(&conn, "pi", "a").unwrap(),
            (at.0.into(), at.1.into())
        );
        assert_eq!(storage_of(&conn, "pi", "a").unwrap(), None, "{left:?}");
        assert_eq!(ids_of_chat(&conn, "a").unwrap(), []);
    }
    // The name in the middle never held rows: it is an ordinary free name.
    assert_eq!(
        storage_of(&conn, "broca", "b").unwrap(),
        Some(StorageName::own("broca", "b"))
    );

    switch(&conn, omp, pi);
    assert_eq!(storage_of(&conn, "pi", "a").unwrap(), Some(own));
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM chat_storage_names", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a chat stored under its own name needs no row");
}

#[test]
fn two_chats_never_get_one_storage_name() {
    let conn = store();
    switch(&conn, ("pi", "a"), ("broca", "b"));
    let refused = |current, storage| {
        let error = set(&conn, current, &storage).unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
        error.to_string()
    };
    assert!(refused(("omp", "c"), StorageName::own("pi", "a")).contains("storage_name_taken"));
    // The full-text index knows a chat by its session id alone.
    assert!(refused(("omp", "c"), StorageName::own("opencode", "a")).contains("storage_name_taken"));
    // `b`'s rows are under `a`: a chat sent to `b` would find none.
    assert!(refused(("omp", "c"), StorageName::own("broca", "b")).contains("storage_name_mapped"));
    assert!(refused(("omp", " "), StorageName::own("pi", "x")).contains("storage_name_invalid"));
    // The schema refuses it for a writer that skips `set`.
    assert!(conn
        .execute(
            "INSERT INTO chat_storage_names VALUES ('c', 'omp', 'a', 'pi')",
            []
        )
        .is_err());
    // Naming the same storage again changes nothing.
    set(&conn, ("broca", "b"), &StorageName::own("pi", "a")).unwrap();
    assert_eq!(
        storage_of(&conn, "broca", "b").unwrap().unwrap().session(),
        "a"
    );
}

#[test]
fn a_session_id_with_a_chats_rows_holds_no_other_chat_under_any_harness() {
    let conn = store();
    switch(&conn, ("pi", "a"), ("broca", "b"));
    assert_eq!(storage_of(&conn, "opencode", "a").unwrap(), None);
    // A switch that keeps the session id leaves only the old harness behind.
    switch(&conn, ("pi", "same"), ("broca", "same"));
    assert_eq!(storage_of(&conn, "pi", "same").unwrap(), None);
    let stored = storage_of(&conn, "broca", "same").unwrap().unwrap();
    assert_eq!((stored.harness(), stored.session()), ("pi", "same"));
    assert_eq!(
        ids_of_chat(&conn, "same").unwrap(),
        [StorageId::own("same")]
    );
}

/// Each lookup is a search of the primary key or the unique index, so asking
/// before every search and index write costs no scan.
#[test]
fn the_lookups_search_an_index() {
    let conn = store();
    let plan = |sql: &str| -> Vec<String> {
        conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        plan(&MAPPED.replace("?1", "'a'").replace("?2", "'pi'")),
        ["SEARCH chat_storage_names USING INDEX sqlite_autoindex_chat_storage_names_1 (session_id=? AND harness=?)"]
    );
    let left = plan(&HOLDS_ANOTHER_CHAT.replace("?1", "'a'"));
    assert!(
        left.iter().any(|step| step
            == "SEARCH chat_storage_names USING COVERING INDEX sqlite_autoindex_chat_storage_names_2 (storage_session_id=?)"),
        "{left:?}"
    );
    assert!(
        left.iter().all(|step| !step.starts_with("SCAN chat")),
        "{left:?}"
    );
}

/// Why each production file may name one of the four tables. A file that
/// reads or writes a chat's rows there gets the name from `storage_of`.
const NAMES_THE_TABLES: &[(&str, &str)] = &[
    ("storage_name.rs", "the list of the tables"),
    ("context_db_message_index.rs", "snapshot coverage and index rows, by StorageId"),
    ("search/messages.rs", "the indexer and the searches, by StorageName"),
    ("search/background.rs", "truncation, by StorageName"),
    ("search/message_row_map.rs", "pairing, by StorageId"),
    ("search/message_row_map_cleanup.rs", "the clean-up reads stored names and asks chat_stored_at whose they are"),
    ("search/rerank.rs", "candidate texts, by StorageId"),
    ("search/sources.rs", "summary times, by StorageId"),
    ("search/stretches.rs", "message times for a date filter, by StorageName"),
    ("search/summary_words.rs", "summary dates, by StorageId"),
    ("search/summary_words_measurement.rs", "tests only: seeds both synthetic stores"),
    ("search/lab.rs", "the project-wide search, by StorageName"),
    ("search/lab/people.rs", "the person's messages, by StorageId"),
    ("search/lab/direct_search.rs", "tests only: the search that the kept index is compared with, by StorageId"),
    ("search/lab/generated_history.rs", "tests only: writes the generated store"),
    ("summary_dates.rs", "dates, by StorageName"),
    ("upkeep/chunks.rs", "vector upkeep, by StorageId"),
    ("upkeep/cjk_reindex.rs", "works by row number and keeps each row's name"),
    ("app_read/mod.rs", "message times and numbers, by StorageName"),
    ("app_read/search.rs", "the apps' search, by StorageName"),
    ("app_read/summaries.rs", "summary times, by StorageName"),
    ("app_read/project_removal/inventory.rs", "the removal review, by the stored names in its keys"),
    ("module/chat_erase.rs", "none by text; asks ids_of_chat"),
    ("retire/tables.rs", "the delete inventory; delete.rs asks ids_of_chat for these tables"),
    ("retire/delete.rs", "deletes, by StorageId"),
    ("search/retired_text.rs", "erases message index text by its rowid and stored session name"),
    ("retire/fence.rs", "the name of a trigger"),
    ("import/chat_copy.rs", "writes the destination by StorageName; reads the old plugin's own store, which has no mapping"),
    ("import/run.rs", "asks storage_of before it takes a destination"),
    ("import/check.rs", "reads the old plugin's own store, which has no mapping"),
    ("import/positions.rs", "reads the old plugin's own store, which has no mapping"),
    ("import/snapshot.rs", "names the old plugin's tables that its damage check reads"),
    ("app_move/listing.rs", "lists chats in the old plugin's private copy, which has no storage-name mapping"),
    ("app_move/replacement.rs", "swaps two copies of a moved chat that nobody has opened yet, each stored under its own name"),
    ("import/scan.rs", "reads the old plugin's own store, which has no mapping"),
    ("import/tags.rs", "reads the old plugin's own store, which has no mapping"),
    ("agent_data/moved.rs", "the inventory of what an archive leaves out"),
    ("agent_data/install.rs", "an install, which a chat stored under another name is refused before"),
    ("agent_data/trial.rs", "an install's trial, refused with it"),
    ("doctor/stores.rs", "counts rows without any chat id"),
    ("dreamer/lab/facts.rs", "the newest time of the whole store"),
    ("context_migrations.rs", "schema"),
    ("context_migrations_114.rs", "the retire fence, which finds the row's current chat"),
    ("context_migrations_117.rs", "schema"),
    ("move_batches.rs", "the mover's reads, by StorageId and StorageName"),
    ("move_batches/fts.rs", "the mover's plans of a chat stored under its own name"),
    ("move_in.rs", "the mover, on a chat stored under its own name"),
    ("move_in/runner.rs", "the mover, on a chat stored under its own name"),
    ("move_in/runner/closed_plan.rs", "a move with closed history, by StorageName"),
    ("move_in/runner/snapshot.rs", "the mover, on a chat stored under its own name"),
    ("move_in/runner/stored_rows.rs", "a move with closed history, by StorageName"),
    ("move_renumber.rs", "the mover, on a chat stored under its own name"),
    ("move_renumber/search_move.rs", "the mover, on a chat stored under its own name"),
];

/// A new statement on these tables that takes a chat's current name finds
/// nothing for a chat that switched harness, or deletes another chat's rows.
#[test]
fn only_known_files_name_the_tables_that_keep_a_storage_name() {
    let named = regex::Regex::new(
        r#"(?ix)\b(message_history_source|message_fts_rowid_map|message_history_fts)\b
          |\b(FROM|JOIN|INTO|UPDATE|TABLE|EXISTS|ON)\s+tags\b
          |"tags""#,
    )
    .unwrap();
    let mut unlisted = Vec::new();
    let mut seen = BTreeSet::new();
    for (name, file) in crate::embedded_text_tests::shipped_rust_sources() {
        if crate::base_joined_tests::sqlite_checkpoint_tests::fixture_source(&name) {
            continue;
        }
        let source = crate::embedded_text_tests::source_text(&file);
        let texts = crate::base_joined_tests::sqlite_checkpoint_tests::production_strings(&source);
        for text in texts.iter().filter(|text| named.is_match(text)) {
            // Argument and reply members called `tags`, not the table.
            if text == "\"tags\""
                && !name.starts_with("retire/")
                && !name.starts_with("import/")
                && !name.starts_with("agent_data/")
            {
                continue;
            }
            if NAMES_THE_TABLES.iter().any(|(listed, _)| *listed == name) {
                seen.insert(name.clone());
            } else {
                unlisted.push(format!(
                    "{name}: {}",
                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                ));
            }
        }
    }
    assert!(
        unlisted.is_empty(),
        "SQL that names a table whose rows keep a chat's storage name, in a file not known to ask \
         for that name. Take a &StorageName or &StorageId from storage_name::storage_of instead of \
         the chat's session id, then add the file to NAMES_THE_TABLES with its reason:\n{}",
        unlisted.join("\n")
    );
    // The scan sees the files it is about.
    for file in [
        "search/messages.rs",
        "retire/delete.rs",
        "app_read/search.rs",
        "import/tags.rs",
    ] {
        assert!(seen.contains(file), "{file} is not scanned");
    }
}

/// Two harnesses have a chat under one session id. Whichever of them would
/// switch, its rows can't be given to another name.
#[test]
fn an_id_two_harnesses_use_is_nobodys_storage_name() {
    use super::storage_name_chat_tests::entries;
    use crate::search::messages::{as_pre_fence_indexer, index};
    let new = ("broca", "new");
    for (first, second) in [(("pi", "a"), ("codex", "a")), (("codex", "a"), ("pi", "a"))] {
        let mut conn = store();
        index(&mut conn, first.0, first.1, &entries(1..=5)).unwrap();
        as_pre_fence_indexer(|| index(&mut conn, second.0, second.1, &entries(6..=9))).unwrap();
        for chat in [first, second] {
            let own = StorageName::own(chat.0, chat.1);
            let error = set(&conn, new, &own).unwrap_err().to_string();
            assert!(error.starts_with("storage_name_shared:"), "{error}");
        }
    }
    // Each kind of row is enough.
    for (what, sql) in [
        (
            "progress",
            "INSERT INTO message_history_index(session_id,harness,updated_at) VALUES ('a','codex',1)",
        ),
        (
            "a tag before the chat's",
            "INSERT INTO tags(session_id,harness,tag_number,type) VALUES ('a','codex',1,'message'),('a','pi',2,'message')",
        ),
        (
            "a tag after them",
            "INSERT INTO tags(session_id,harness,tag_number,type) VALUES ('a','pi',1,'message'),('a','codex',2,'message')",
        ),
    ] {
        let conn = store();
        conn.execute_batch(sql).unwrap();
        assert!(set(&conn, new, &StorageName::own("pi", "a")).is_err(), "{what}");
        assert!(
            set(&conn, ("broca", "a"), &StorageName::own("pi", "a")).is_err(),
            "{what}, keeping the id"
        );
    }
    // The chat's own progress under its new harness is not another chat's.
    let conn = store();
    conn.execute(
        "INSERT INTO message_history_index(session_id,harness,updated_at) VALUES ('a','broca',1)",
        [],
    )
    .unwrap();
    set(&conn, ("broca", "a"), &StorageName::own("pi", "a")).unwrap();
}
