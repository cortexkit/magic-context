use super::*;
use crate::context_db::ContextDb;

/// The files in the folder of copies beside `context_db`, with what is in them.
pub(crate) fn copies(context_db: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(folder(context_db)) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries.map(|entry| entry.unwrap().path()).collect();
    files.sort();
    files
        .iter()
        .map(|file| serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap())
        .collect()
}

/// Make every copy fail until [`allow`].
pub(crate) fn refuse(context_db: &Path) {
    std::fs::write(folder(context_db), "a file where the folder has to be").unwrap();
}

pub(crate) fn allow(context_db: &Path) {
    std::fs::remove_file(folder(context_db)).unwrap();
}

/// The file of a copy of one summary of the chat, whose row is gone again.
pub(crate) fn copy_of(db: &ContextDb, harness: &str, session: &str) -> PathBuf {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                 title, content, importance, created_at)
             VALUES (?1, ?2, 0, 1, 2, 'Work', 'words of the chat', 'high', 1)",
            [session, harness],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        copy(conn, &db.path, harness, session, 0).unwrap();
        conn.execute("DELETE FROM compartments WHERE id = ?1", [id])
            .unwrap();
        let file = file(&db.path, harness, session, id);
        assert!(file.exists());
        file
    })
}

fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    (dir, db)
}

/// Give the chat a row in `mc.db`, so that it is not gone.
fn known(db: &ContextDb, harness: &str, session: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
             VALUES (?1, ?2, 'project', 1)",
            [session, harness],
        )
    })
    .unwrap();
}

#[test]
fn a_copy_holds_every_value_with_the_type_the_store_has() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO compartments (id, session_id, harness, sequence, start_message, end_message,
                 title, content, p1, p2, p3, importance, p1_embedding, created_at)
             VALUES (7, 's', 'pi', 2, 5, 9007199254740993, 'Title', CAST(X'ff61' AS TEXT), NULL, X'00ff',
                 'high', 9e999, X'0a', 'yesterday');
             INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                 title, content, created_at)
             VALUES ('s', 'pi', 1, 3, 4, 'Whole', 'Whole', 1), ('other', 'pi', 2, 3, 4, 'Other', 'Other', 1);",
        )
        .unwrap();
        copy(conn, &db.path, "pi", "s", 2).unwrap();
    });
    let kept = copies(&db.path);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["harness"], "pi");
    assert_eq!(kept[0]["session"], "s");
    let rows = kept[0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "only this chat's rows from that sequence on");
    for (column, value) in [
        ("id", json!({"integer": 7})),
        ("end_message", json!({"integer": 9_007_199_254_740_993_i64})),
        ("title", json!({"text": "Title"})),
        ("content", json!({"text_hex": "ff61"})),
        ("p1", Value::Null),
        ("p2", json!({"blob_hex": "00ff"})),
        ("p1_embedding", json!({"blob_hex": "0a"})),
        ("importance", json!({"real": "inf"})),
        ("created_at", json!({"text": "yesterday"})),
        ("rebase_status", json!({"text": "ok"})),
    ] {
        assert_eq!(rows[0].get(column), Some(&value), "{column}");
    }
}

#[cfg(unix)]
#[test]
fn only_the_owner_can_read_a_copy() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, db) = store();
    let file = copy_of(&db, "pi", "s");
    for (path, mode) in [(file.as_path(), 0o600), (file.parent().unwrap(), 0o700)] {
        let found = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(found & 0o777, mode, "{}", path.display());
    }
}

/// A copied summary whose replacement was not stored is copied again by the
/// next try. A later damage of the same chat is another event.
#[test]
fn a_second_try_writes_the_same_file_and_a_second_damage_another() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let damaged = |sequence: i64| {
            conn.execute(
                "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                     title, content, importance, created_at)
                 VALUES ('s', 'pi', ?1, 1, 2, 'Work', 'Work', 'high', 1)",
                [sequence],
            )
            .unwrap();
        };
        damaged(0);
        copy(conn, &db.path, "pi", "s", 0).unwrap();
        copy(conn, &db.path, "pi", "s", 0).unwrap();
        assert_eq!(copies(&db.path).len(), 1);
        conn.execute("DELETE FROM compartments", []).unwrap();
        damaged(0);
        copy(conn, &db.path, "pi", "s", 0).unwrap();
        assert_eq!(copies(&db.path).len(), 2);
    });
}

#[test]
fn removing_a_chats_copies_leaves_those_of_others() {
    let (_dir, db) = store();
    let files = [("pi", "s"), ("opencode", "s"), ("pi", "s-2")]
        .map(|(harness, session)| copy_of(&db, harness, session));
    let left = || files.each_ref().map(|file| file.exists());
    // What a crash in the middle of a write leaves.
    let name = files[0].file_name().unwrap().to_string_lossy();
    let unfinished = files[0].with_file_name(format!(".{name}.1.2.0.tmp"));
    std::fs::write(&unfinished, "words of the chat").unwrap();

    remove(&db.path, Some("pi"), "s").unwrap();
    assert_eq!(left(), [false, true, true]);
    assert!(!unfinished.exists());
    remove(&db.path, None, "s").unwrap();
    assert_eq!(left(), [false, false, true]);
    remove(&db.path, None, "s-2").unwrap();
    assert!(!folder(&db.path).exists(), "an empty folder goes too");
    remove(&db.path, None, "s-2").unwrap();
}

#[test]
fn a_start_deletes_only_the_copies_of_chats_that_are_gone() {
    let (_dir, db) = store();
    let gone = copy_of(&db, "pi", "gone");
    let here = copy_of(&db, "pi", "here");
    known(&db, "pi", "here");
    let unfinished = here.with_file_name(".unfinished.json.1.2.0.tmp");
    std::fs::write(&unfinished, "words of the chat").unwrap();
    // The rows of a chat that went on under another harness have its new name.
    let moved = copy_of(&db, "pi", "before");
    known(&db, "broca", "after");
    let record = json!({
        "version": 3, "state": "moved", "source_runner_entries": true,
        "source_harness": "pi", "source_session": "before",
        "runner": "broca", "harness": "broca", "session": "after",
    })
    .to_string();
    db.with_connection(|conn| {
        for (harness, session) in [("pi", "before"), ("broca", "after")] {
            conn.execute(
                "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, ?2)",
                [crate::move_in::fence_key(harness, session), record.clone()],
            )
            .unwrap();
        }
    });

    sweep(&db.path, crate::start::damaged_chat_gone);
    assert!(!gone.exists());
    assert!(!unfinished.exists());
    assert!(here.exists());
    assert!(moved.exists(), "the chat goes on");

    db.with_connection(|conn| {
        conn.execute(
            "DELETE FROM session_projects WHERE session_id = 'after'",
            [],
        )
    })
    .unwrap();
    sweep(&db.path, crate::start::damaged_chat_gone);
    assert!(!moved.exists());
    assert!(here.exists());
}
