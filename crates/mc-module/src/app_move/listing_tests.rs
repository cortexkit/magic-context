use super::*;
use crate::context_db::ContextDb;

#[test]
fn chat_marks_cover_search_notes_and_drop_edits_without_new_ids_or_times() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "INSERT INTO notes (session_id,harness,type,status,content,created_at,updated_at)
              VALUES ('chat','pi','session','active','old note',1,1);
            INSERT INTO pending_ops (session_id,harness,tag_id,operation,queued_at)
              VALUES ('chat','pi',1,'drop',1);
             INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
               VALUES ('chat','pi','m1',1,'v1','old-hash','user',1);",
        )?;
        let fingerprint = || chat_mark(conn, "pi", "chat");
        let mut previous = fingerprint()?;
        for edit in [
            "UPDATE notes SET content='edited note'",
            "UPDATE pending_ops SET tag_id=2",
            "UPDATE message_history_source SET normalized_content_hash='new-hash'",
        ] {
            conn.execute(edit, [])?;
            let next = fingerprint()?;
            assert_ne!(previous, next, "{edit} must trigger another copy");
            previous = next;
        }
        conn.execute(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
               VALUES ('chat',2,'without-source','user','derived leftover')",
            [],
        )?;
        assert_eq!(previous, fingerprint()?);
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
}

#[test]
fn fingerprint_12000_summaries_across_300_chats() {
    measure_chat_marks(0);
}

#[test]
#[ignore = "large disk-backed timing fixture"]
fn fingerprint_12000_summaries_and_1m_message_sources_across_300_chats() {
    measure_chat_marks(1_000_000);
}

fn measure_chat_marks(message_count: usize) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch("WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<11999)
            INSERT INTO compartments (session_id,harness,sequence,start_message,end_message,
              start_message_id,end_message_id,title,content,p1,created_at)
            SELECT printf('chat-%03d',i/40),'pi',i%40+1,i%40+1,i%40+1,
              printf('m%d',i%40+1),printf('m%d',i%40+1),'title',hex(zeroblob(1024)),'tier',1 FROM n;")?;
        let inserted = conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 0 WHERE ?1>0 UNION ALL SELECT i+1 FROM n WHERE i+1<?1)
             INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
             SELECT printf('chat-%03d',i%300),'pi',printf('m%d',i/300+1),i/300+1,'v1',printf('%064x',i),'user',1 FROM n",
            [message_count as i64],
        )?;
        assert_eq!(inserted, message_count);
        let started = std::time::Instant::now();
        let mut marks = std::collections::BTreeSet::new();
        for chat in 0..300 {
            let session = format!("chat-{chat:03}");
            marks.insert(chat_mark(conn, "pi", &session)?);
        }
        eprintln!("fingerprinted 12,000 summaries (2 KiB each) and {message_count} source rows across 300 chats in {:?}", started.elapsed());
        assert_eq!(marks.len(), 300);
        Ok::<_, rusqlite::Error>(())
    }).unwrap();
}
