use super::*;

fn exists(conn: &Connection, sql: &str, values: impl rusqlite::Params) -> bool {
    conn.prepare(sql).unwrap().exists(values).unwrap()
}

fn introduce_session_conflict(f: &Fixture) {
    Connection::open(f.backup.join("sessions.db"))
        .unwrap()
        .execute_batch(
            "CREATE UNIQUE INDEX one_decision_per_version ON view_decisions(view_version);
         INSERT INTO view_decisions VALUES ('runner','pi','backup-chat',73,1,'{}');",
        )
        .unwrap();
}

#[test]
fn a_chat_conflict_rolls_back_both_stores_and_the_split_commit_replays() {
    let fixture = |conflict| {
        let f = Fixture::new();
        seed(&f);
        if conflict {
            introduce_session_conflict(&f);
        }
        f
    };
    for conflict in [true, false] {
        let original = fixture(conflict);
        let (context, store) = original.finish();
        assert!(store
            .load(&SessionRef::new("runner", HARNESS, "quick"))
            .is_some());
        assert_eq!(
            store
                .load(&SessionRef::new("runner", HARNESS, "chat-local"))
                .is_some(),
            !conflict
        );
        context.with_connection(|db| {
            assert_eq!(
                exists(
                    db,
                    "SELECT 1 FROM compartments WHERE session_id = 'chat-local'",
                    []
                ),
                !conflict
            );
            assert_eq!(
                exists(
                    db,
                    "SELECT 1 FROM notes WHERE session_id = 'chat-local'",
                    []
                ),
                !conflict
            );
            let note = super::super::Notice::read(db).unwrap().unwrap();
            assert_eq!(note.chats, usize::from(conflict));
        });
        drop((context, store));

        let retry = fixture(conflict);
        let cut = std::panic::catch_unwind(|| {
            let _ = retry.open(&BTreeSet::new(), |boundary| {
                if boundary == Boundary::Kept(Kept::SessionChat(0)) {
                    std::panic::panic_any(boundary);
                }
            });
        })
        .unwrap_err();
        assert_eq!(
            cut.downcast_ref::<Boundary>(),
            Some(&Boundary::Kept(Kept::SessionChat(0)))
        );
        drop(retry.finish());
        assert_eq!(kept_tables(&retry), kept_tables(&original));
    }
}

#[test]
fn missing_saved_text_leaves_the_chat_without_its_saved_state() {
    let f = Fixture::new();
    seed(&f);
    Connection::open(f.undo.join("sessions.db"))
        .unwrap()
        .execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM state_texts;")
        .unwrap();
    let (context, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_none());
    context.with_connection(|db| {
        assert!(exists(
            db,
            "SELECT 1 FROM compartments WHERE session_id = 'chat-local'",
            []
        ));
        assert_eq!(super::super::Notice::read(db).unwrap().unwrap().chats, 0);
    });
}

fn publication(chat: &str, harness: &str, fact: &str, moved: bool) -> String {
    let (state, reservation) = if moved {
        ("in_flight", "'agent-data:cut-1'")
    } else {
        ("retryable", "NULL")
    };
    format!(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order,committed_at)
            VALUES ('P1','pj-restore','{chat}',1,20);
         INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,stage,session_id,harness,child_session_id,carrier,state,request_json,started_at)
            VALUES ('t1','pj-restore','P1',1,'turn_one','{chat}','{harness}','child','runner','published','{{}}',1);
         INSERT INTO memory_pending_facts(id,project_path,publication_id,fact_index,category,content,anchor_known,state,fact_attempts,reserved_stage_key)
            VALUES (5,'pj-restore','P1',0,'Decisions','{fact}',1,'{state}',0,{reservation});"
    )
}

#[test]
fn a_dangling_fact_link_and_a_fractional_chat_value_leave_only_those_chats_out() {
    let f = Fixture::new();
    seed(&f);
    let old = db(&f.undo);
    old.execute_batch(&publication("dangling", HARNESS, "Unusable fact", false))
        .unwrap();
    old.execute_batch(
        "PRAGMA foreign_keys=OFF;
        INSERT INTO memory_fact_block_links(fact_id,block_id) VALUES (5,999);
        UPDATE compartments SET importance = 5.5 WHERE session_id = 'chat-local';",
    )
    .unwrap();
    drop(old);
    let (context, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "quick"))
        .is_some());
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_none());
    context.with_connection(|db| {
        assert_eq!(super::super::Notice::read(db).unwrap().unwrap().chats, 2);
        assert!(!exists(
            db,
            "SELECT 1 FROM memory_publications WHERE publication_id = 'P1'",
            []
        ));
    });
}

/// The rows around a chat or a memory are copied by a statement that reads
/// none of their values, so a value of the wrong kind would arrive here.
#[test]
fn a_wrong_value_beside_a_chat_or_a_memory_leaves_only_that_one_out() {
    let f = Fixture::new();
    seed(&f);
    let old = db(&f.undo);
    memory(&old, 41, ("project", PROJECT), "History can't be read", 3);
    memory(&old, 42, ("project", PROJECT), "History can be read", 4);
    old.execute_batch(
        "INSERT INTO memory_history (memory_id, revision, previous_text, applied_at, reason, evidence_json, source_ids_json, decision_key)
           VALUES (41,1,'before',3.5,'edit','[]','[]','edit-41'), (42,1,'before',3,'edit','[]','[]','edit-42');
         UPDATE session_agent SET first_seen_at = 1.5 WHERE session = 'chat-local';",
    )
    .unwrap();
    drop(old);
    let (context, store) = f.finish();
    let kept = |session| {
        store
            .load(&SessionRef::new("runner", HARNESS, session))
            .is_some()
    };
    assert!(!kept("chat-local") && kept("quick"));
    context.with_connection(|db| {
        let memory = |text: &str| exists(db, "SELECT 1 FROM memories WHERE content = ?1", [text]);
        assert!(!memory("History can't be read") && memory("History can be read"));
        assert!(!exists(
            db,
            "SELECT 1 FROM memory_history WHERE decision_key = 'edit-41'",
            []
        ));
        let left_out = super::super::Notice::read(db).unwrap().unwrap();
        assert_eq!((left_out.chats, left_out.memories), (1, 1));
    });
}

#[test]
fn a_renamed_chat_keeps_its_rows_but_not_the_publication_the_backup_already_has() {
    let f = Fixture::new();
    db(&f.backup)
        .execute_batch(&publication(
            "before-switch",
            "opencode2",
            "Backed up fact",
            false,
        ))
        .unwrap();
    let old = db(&f.undo);
    old.execute_batch(&publication("after-switch", HARNESS, "New fact", false))
        .unwrap();
    summary(&old, "after-switch", 1);
    drop(old);
    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert!(exists(
            db,
            "SELECT 1 FROM compartments WHERE session_id = 'after-switch'",
            []
        ));
        assert_eq!(table(db, "memory_publications").len(), 1);
        assert_eq!(table(db, "memory_pending_facts").len(), 1);
        assert!(exists(
            db,
            "SELECT 1 FROM memory_pending_facts WHERE content = 'Backed up fact'",
            []
        ));
        assert_eq!(super::super::Notice::read(db).unwrap().unwrap().chats, 0);
    });
}

#[test]
fn moved_away_chats_are_not_copied_and_backed_up_names_are_closed_before_service() {
    let f = Fixture::new();
    seed(&f);
    db(&f.undo)
        .execute_batch(&publication("chat-local", HARNESS, "Reserved fact", true))
        .unwrap();
    db(&f.backup)
        .execute_batch(&publication(
            "moved-in-backup",
            HARNESS,
            "Reserved backup fact",
            true,
        ))
        .unwrap();
    let old_journal = crate::agent_data::journal::path(&f.undo.join("mc.db"));
    fs::create_dir(old_journal.parent().unwrap()).unwrap();
    let released = |session| {
        json!({
            "runner":"runner", "harness":HARNESS, "session":session,
            "released":{"cut":"cut-1", "holder":"other", "holder_box":"box"}
        })
    };
    let bytes = serde_json::to_vec(&json!({"format": "mc-agent-data-journal/1", "sessions": [released("chat-local"), released("moved-in-backup")]})).unwrap();
    fs::write(&old_journal, &bytes).unwrap();
    // This computer's own backup, from before both chats moved away.
    let mut handoff = Handoff::new(crate::MODULE_ID, vec![]).with_undo(f.undo.to_str().unwrap());
    handoff.this_computer = true;
    Restored::write(&f.backup, &handoff, NOW as u64).unwrap();
    let (context, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_none());
    for name in ["chat-local", "moved-in-backup"] {
        let fault = crate::agent_data::refuse_offline(&f.backup.join("mc.db"), [(HARNESS, name)])
            .unwrap_err();
        assert!(fault.contains("session_moved"), "{fault}");
    }
    context.with_connection(|db| {
        assert!(!exists(db, "SELECT 1 FROM compartments WHERE session_id = 'chat-local'", []));
        assert_eq!(table(db, "memory_pending_facts").len(), 1);
        assert!(exists(db, "SELECT 1 FROM memory_pending_facts WHERE state = 'in_flight' AND reserved_stage_key = 'agent-data:cut-1'", []));
    });
    assert_eq!(fs::read(&old_journal).unwrap(), bytes);
}

#[test]
fn a_foreign_backup_refuses_overlapping_local_fonsos_without_touching_either_copy() {
    let f = Fixture::new();
    seed(&f);
    summary(&db(&f.backup), "chat-local", 2);
    let paths = [&f.backup, &f.undo]
        .into_iter()
        .flat_map(|folder| [folder.join("mc.db"), folder.join("sessions.db")])
        .collect::<Vec<_>>();
    let bytes = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>()
    };
    let before = bytes(&paths);
    assert!(f
        .open(&BTreeSet::new(), |boundary| {
            assert!(matches!(
                boundary,
                Boundary::ContextOpened | Boundary::StoresOpened
            ));
        })
        .err()
        .unwrap()
        .contains("fonso_not_made_here"));
    assert_eq!(
        Restored::status(&f.backup).unwrap(),
        RestoredStatus::Refused {
            code: "fonso_not_made_here".into()
        }
    );
    assert_eq!(bytes(&paths), before);
}

/// The chats of a backup in an older format are compared once it is upgraded.
#[test]
fn an_older_backup_with_a_local_fonso_is_refused_after_its_upgrade() {
    let f = Fixture::new();
    seed(&f);
    fs::remove_file(f.backup.join("mc.db")).unwrap();
    let mut old = db(&f.backup);
    old.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    crate::context_migrations::upgrade_through(
        &mut old,
        i64::from(crate::context_db::PLUGIN_SCHEMA_VERSION),
        106,
    )
    .unwrap();
    summary(&old, "chat-local", 2);
    drop(old);
    let undo = fs::read(f.undo.join("mc.db")).unwrap();
    let refused = f.open(&BTreeSet::new(), |boundary| {
        assert!(matches!(
            boundary,
            Boundary::ContextOpened | Boundary::StoresOpened
        ));
    });
    assert!(refused.err().unwrap().contains("fonso_not_made_here"));
    assert_eq!(fs::read(f.undo.join("mc.db")).unwrap(), undo);
}

#[test]
fn overlapping_backups_allow_each_exception_without_replacing_the_backup() {
    for exception in ["this_computer", "released", "erased", "lost", "unowned"] {
        let f = Fixture::new();
        seed(&f);
        summary(&db(&f.backup), "chat-local", 2);
        let mut lost = BTreeSet::new();
        match exception {
            "this_computer" => {
                let mut handoff =
                    Handoff::new(crate::MODULE_ID, vec![]).with_undo(f.undo.to_str().unwrap());
                handoff.this_computer = true;
                Restored::write(&f.backup, &handoff, NOW as u64).unwrap();
            }
            "released" => {
                let previous = crate::agent_data::Journal::load(crate::agent_data::journal::path(
                    &f.undo.join("mc.db"),
                ));
                previous
                    .change(|contents| {
                        let entry = contents.session_mut("runner", HARNESS, "chat-local");
                        entry.released = Some(crate::agent_data::journal::Released {
                            cut: "cut-1".into(),
                            holder: "other".into(),
                            holder_box: None,
                            archive: None,
                        });
                        entry.baseline = Some("recorded-by-the-release".into());
                    })
                    .unwrap();
            }
            "erased" => {
                db(&f.undo)
                    .execute(
                        "INSERT INTO context_store_meta VALUES (?1, '1')",
                        [format!("{}chat-local", crate::import::DELETED_CHAT_PREFIX)],
                    )
                    .unwrap();
            }
            "lost" => {
                lost.insert("fon_alder".to_owned());
            }
            "unowned" => {
                db(&f.undo)
                    .execute("DELETE FROM session_agent", [])
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let (context, _) = f
            .open(&lost, |_| ())
            .unwrap_or_else(|error| panic!("{exception}: {error}"));
        context.with_connection(|db| {
            assert_eq!(
                db.query_row(
                    "SELECT sequence FROM compartments WHERE session_id='chat-local'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
                2
            )
        });
        if exception == "released" {
            let journal = crate::agent_data::Journal::load(crate::agent_data::journal::path(
                &f.backup.join("mc.db"),
            ));
            let contents = journal.contents().unwrap();
            // It had gone to the lost computer, so the backup's copy is open.
            assert_eq!(contents.session("runner", HARNESS, "chat-local"), None);
            context.with_connection(|db| {
                assert!(
                    crate::agent_data::restored_baseline::read(db, HARNESS, "chat-local")
                        .unwrap()
                        .is_some()
                )
            });
        }
    }
}

#[test]
fn an_unreadable_previous_move_journal_is_treated_as_empty() {
    let f = Fixture::new();
    seed(&f);
    let journal = crate::agent_data::journal::path(&f.undo.join("mc.db"));
    fs::create_dir(journal.parent().unwrap()).unwrap();
    fs::write(&journal, b"unfinished JSON").unwrap();
    let (_, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_some());
    assert_eq!(fs::read(journal).unwrap(), b"unfinished JSON");
    assert!(!crate::agent_data::journal::path(&f.backup.join("mc.db")).exists());
}

#[test]
fn restore_carry_commits_both_stores_with_fullfsync_enabled() {
    let f = Fixture::new();
    seed(&f);
    db(&f.backup)
        .execute_batch(
            "CREATE TRIGGER ensure_context_restore_sync BEFORE INSERT ON context_store_meta
         WHEN new.key LIKE 'restore:%' AND (SELECT fullfsync FROM pragma_fullfsync) <> 1
         BEGIN SELECT RAISE(ABORT, 'restore must request durable context commits'); END;",
        )
        .unwrap();
    Connection::open(f.backup.join("sessions.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER ensure_sessions_restore_sync BEFORE INSERT ON sessions
         WHEN (SELECT fullfsync FROM pragma_fullfsync) <> 1
         BEGIN SELECT RAISE(ABORT, 'restore must request durable session commits'); END;",
        )
        .unwrap();
    let (_, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_some());
}

#[test]
fn observations_and_new_memory_children_are_carried_but_same_memory_keeps_its_backup_version() {
    let f = Fixture::new();
    let (old, backup) = (db(&f.undo), db(&f.backup));
    let scope = ("project", PROJECT);
    memory(&old, 1, scope, "Taught again here", 3);
    memory(&backup, 1, scope, "Taught again here", 2);
    backup
        .execute_batch("UPDATE memories SET status = 'archived', created_at = 1 WHERE id = 1;")
        .unwrap();
    memory(&old, 2, scope, "Same local memory, changed here", 3);
    memory(&backup, 2, scope, "Same local memory in the backup", 2);
    memory(&old, 3, scope, "Same shared memory, changed here", 3);
    memory(&backup, 4, scope, "Same shared memory in the backup", 2);
    old.execute_batch("UPDATE memories SET global_id = 's.m3' WHERE id = 3;")
        .unwrap();
    backup
        .execute_batch("UPDATE memories SET global_id = 's.m3' WHERE id = 4;")
        .unwrap();
    old.execute_batch(
        "INSERT INTO memory_observations (content, session_id, created_at) VALUES ('Prefers tea', 'chat', 5);
         INSERT INTO memory_history (memory_id, revision, previous_text, applied_at, reason, evidence_json, source_ids_json, decision_key)
           VALUES (1,1,'original wording',3,'edit','[]','[]','edit-1'),
                  (2,1,'not in the backup',3,'edit','[]','[]','edit-2');
         INSERT INTO memory_clause_evidence VALUES (1,1,0,'hash','[\"evidence\"]');
         INSERT INTO memory_verifications (memory_id, file_path, verified_at) VALUES (1,'src/tea.rs',3);",
    ).unwrap();
    drop((old, backup));
    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert!(exists(db, "SELECT 1 FROM memory_observations WHERE content = 'Prefers tea'", []));
        assert!(!exists(db, "SELECT 1 FROM memories WHERE content LIKE '%changed here'", []));
        assert_eq!(table(db, "memories").len(), 4);
        let new_id: i64 = db.query_row("SELECT id FROM memories WHERE content = 'Taught again here' AND status = 'active'", [], |row| row.get(0)).unwrap();
        assert_ne!(new_id, 1);
        assert_eq!(table(db, "memory_history").len(), 1);
        assert!(exists(db, "SELECT 1 FROM memory_history WHERE memory_id = ?1 AND previous_text = 'original wording'", [new_id]));
        assert!(exists(db, "SELECT 1 FROM memory_clause_evidence WHERE memory_id = ?1 AND text_hash = 'hash'", [new_id]));
        assert!(exists(db, "SELECT 1 FROM memory_verifications WHERE memory_id = ?1 AND file_path = 'src/tea.rs'", [new_id]));
    });
}

#[test]
fn unreadable_backup_memory_fields_do_not_prevent_the_take_over() {
    let f = Fixture::new();
    let backup = db(&f.backup);
    let undo = db(&f.undo);
    memory(
        &backup,
        1,
        ("project", "pj-unrelated"),
        "Unrelated backup fact",
        4,
    );
    memory(
        &backup,
        2,
        ("project", PROJECT),
        "Unreadable backup version",
        4,
    );
    memory(&undo, 2, ("project", PROJECT), "Readable local version", 7);
    memory(&undo, 3, ("project", PROJECT), "Other local fact", 7);
    memory(&undo, 4, ("project", PROJECT), "Unreadable local fact", 7);
    backup
        .execute_batch("UPDATE memories SET content=CAST(x'ff' AS TEXT) WHERE id IN (1,2)")
        .unwrap();
    undo.execute_batch("UPDATE memories SET content=CAST(x'fe' AS TEXT) WHERE id=4")
        .unwrap();
    summary(&undo, "local-chat", 1);
    drop((backup, undo));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert!(exists(
            db,
            "SELECT 1 FROM memories WHERE content='Readable local version'",
            []
        ));
        assert!(exists(
            db,
            "SELECT 1 FROM memories WHERE content='Other local fact'",
            []
        ));
        assert!(exists(
            db,
            "SELECT 1 FROM compartments WHERE session_id='local-chat'",
            []
        ));
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM memories WHERE hex(content)='FF'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        assert!(!exists(
            db,
            "SELECT 1 FROM memories WHERE hex(content)='FE'",
            []
        ));
        assert_eq!(super::super::Notice::read(db).unwrap().unwrap().memories, 1);
    });
}

#[test]
fn an_unreadable_local_chat_name_stays_behind_and_the_other_chats_are_carried() {
    let f = Fixture::new();
    let undo = db(&f.undo);
    summary(&undo, "broken-local-chat", 1);
    undo.execute_batch("UPDATE compartments SET session_id=CAST(x'ff' AS TEXT)")
        .unwrap();
    summary(&undo, "local-chat", 1);
    let sessions = Store::open(&f.undo.join("sessions.db")).unwrap();
    for chat in ["broken-local-chat", "local-chat"] {
        sessions
            .save(&SessionRef::new("runner", HARNESS, chat), &state())
            .unwrap();
    }
    sessions
        .with_connection_for_restore(|db| {
            db.execute_batch(
                "UPDATE sessions SET session=CAST(x'ff' AS TEXT) WHERE session='broken-local-chat'",
            )
        })
        .unwrap();
    drop((undo, sessions));

    let ((context, sessions), log) = crate::test_log::logged(|| f.finish());
    assert_eq!(log.matches("unreadable name").count(), 2, "{log}");
    context.with_connection(|db| {
        assert!(exists(
            db,
            "SELECT 1 FROM compartments WHERE session_id='local-chat'",
            []
        ));
        assert!(!exists(
            db,
            "SELECT 1 FROM compartments WHERE hex(session_id)='FF'",
            []
        ));
    });
    sessions
        .with_connection_for_restore(|db| {
            assert!(exists(
                db,
                "SELECT 1 FROM sessions WHERE session='local-chat'",
                []
            ));
            assert!(!exists(
                db,
                "SELECT 1 FROM sessions WHERE hex(session)='FF'",
                []
            ));
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
}

#[test]
fn unreadable_backup_chat_names_do_not_prevent_carrying_a_different_chat() {
    let f = Fixture::new();
    let backup = db(&f.backup);
    let undo = db(&f.undo);
    summary(&backup, "broken-backup-chat", 1);
    backup
        .execute_batch("UPDATE compartments SET session_id=CAST(x'ff' AS TEXT)")
        .unwrap();
    summary(&undo, "local-chat", 1);
    let sessions = Store::open(&f.backup.join("sessions.db")).unwrap();
    sessions
        .save(
            &SessionRef::new("runner", HARNESS, "broken-backup-chat"),
            &state(),
        )
        .unwrap();
    sessions
        .with_connection_for_restore(|db| {
            db.execute_batch("UPDATE sessions SET session=CAST(x'ff' AS TEXT)")
        })
        .unwrap();
    drop((backup, undo, sessions));

    let (context, _) = f.finish();
    context.with_connection(|db| {
        assert!(exists(
            db,
            "SELECT 1 FROM compartments WHERE session_id='local-chat'",
            []
        ));
        assert!(exists(
            db,
            "SELECT 1 FROM compartments WHERE hex(session_id)='FF'",
            []
        ));
    });
}

#[test]
fn malformed_memories_notes_and_primers_do_not_end_carry_over() {
    let f = Fixture::new();
    seed(&f);
    let old = db(&f.undo);
    old.execute_batch(
        "UPDATE memories SET importance = 1.5 WHERE id = 1;
         UPDATE notes SET content = x'4142' WHERE id = 3;
         UPDATE primers SET updated_at = 1.5;",
    )
    .unwrap();
    drop(old);
    let (context, store) = f.finish();
    assert!(store
        .load(&SessionRef::new("runner", HARNESS, "chat-local"))
        .is_some());
    context.with_connection(|db| {
        let note = super::super::Notice::read(db).unwrap().unwrap();
        assert_eq!((note.chats, note.memories, note.notes), (0, 1, 2));
        assert!(exists(
            db,
            "SELECT 1 FROM memories WHERE content = 'Workspace memory'",
            []
        ));
        assert!(!exists(
            db,
            "SELECT 1 FROM memories WHERE content = 'Old local memory'",
            []
        ));
        assert!(!exists(db, "SELECT 1 FROM primers", []));
    });
}

#[cfg(unix)]
#[test]
fn scratch_cleanup_does_not_follow_links_or_remove_other_directories() {
    let f = Fixture::new();
    let save = f.backup.join("another-folder");
    let abandoned = f.backup.join(".mc-restore-left");
    let link = f.backup.join(".mc-restore-link");
    fs::create_dir(&save).unwrap();
    fs::create_dir(&abandoned).unwrap();
    std::os::unix::fs::symlink(&f.undo, abandoned.join("undo")).unwrap();
    std::os::unix::fs::symlink(&f.undo, &link).unwrap();
    fs::hard_link(f.undo.join("mc.db"), abandoned.join("mc.db")).unwrap();
    let before = files(&f.undo);
    drop(f.finish());
    assert!(!abandoned.exists());
    assert!(link.is_symlink() && save.is_dir());
    assert_eq!(files(&f.undo), before);
    fs::create_dir(&abandoned).unwrap();
    drop(f.finish());
    assert!(!abandoned.exists(), "ordinary startup also removes scratch");
}

#[test]
fn the_readability_list_covers_all_tables_read_from_undo() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::{collections::BTreeSet, sync::Mutex};

    fn record(conn: &mut Connection, db: &'static str, into: &Arc<Mutex<BTreeSet<String>>>) {
        let into = Arc::clone(into);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if ctx.database_name != Some(db) {
                return Authorization::Allow;
            }
            if let AuthAction::Read { table_name, .. } = ctx.action {
                into.lock().unwrap().insert(table_name.to_owned());
            }
            Authorization::Allow
        }))
        .unwrap();
    }

    let f = Fixture::new();
    seed(&f);
    let marker = Restored::take(&f.backup).unwrap().unwrap();
    let progress = super::super::Progress::new(&marker);
    let old_context_path = f.undo.join("mc.db");
    let old_sessions_path = f.undo.join("sessions.db");
    let mut old_context = crate::sqlite_checkpoint::immutable(&old_context_path).unwrap();
    let mut old_sessions = crate::sqlite_checkpoint::immutable(&old_sessions_path).unwrap();
    let mut context = db(&f.backup);
    let mut sessions = Connection::open(f.backup.join("sessions.db")).unwrap();
    context
        .execute(
            "ATTACH DATABASE ?1 AS import_source",
            [crate::sqlite_checkpoint::immutable_uri(&old_context_path).unwrap()],
        )
        .unwrap();
    sessions
        .execute(
            "ATTACH DATABASE ?1 AS previous",
            [crate::sqlite_checkpoint::immutable_uri(&old_sessions_path).unwrap()],
        )
        .unwrap();
    let context_reads = Arc::new(Mutex::new(BTreeSet::new()));
    let session_reads = Arc::new(Mutex::new(BTreeSet::new()));
    record(&mut context, "import_source", &context_reads);
    record(&mut sessions, "previous", &session_reads);
    record(&mut old_context, "main", &context_reads);
    record(&mut old_sessions, "main", &session_reads);
    super::super::carry_on(
        &mut context,
        &mut sessions,
        (Some(&old_context), Some(&old_sessions)),
        "table_coverage",
        &BTreeSet::new(),
        super::super::Carry {
            progress: &progress,
            scratch: &f.backup,
            key: "table_coverage",
            now: NOW,
            lost: &BTreeSet::new(),
            check_stop: || Ok(()),
            reached: |_| (),
        },
    )
    .unwrap();
    for (kind, old, seen) in [
        (
            super::super::source::Kind::Context,
            old_context,
            context_reads,
        ),
        (
            super::super::source::Kind::Sessions,
            old_sessions,
            session_reads,
        ),
    ] {
        let checked: BTreeSet<_> = kind.carried_tables(&old).unwrap().into_iter().collect();
        let source_tables: BTreeSet<_> = old.prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND rootpage > 0 AND name NOT GLOB 'sqlite_*'",
        ).unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        let seen = seen.lock().unwrap();
        let missing: Vec<_> = seen
            .intersection(&source_tables)
            .filter(|name| !checked.contains(*name))
            .collect();
        assert!(missing.is_empty(), "readability check omits {missing:?}");
        assert!(seen.intersection(&source_tables).next().is_some());
    }
}

#[tokio::test]
async fn skipped_local_records_appear_as_one_durable_diagnostics_finding() {
    let f = Fixture::new();
    seed(&f);
    introduce_session_conflict(&f);
    let old = db(&f.undo);
    old.execute_batch(
        "UPDATE memories SET importance = 1.5 WHERE id = 1;
        UPDATE notes SET content = x'4142' WHERE id = 3;",
    )
    .unwrap();
    drop(old);
    drop(f.finish());
    let (mut context, _) = f.finish();
    // A report over the last minute, two minutes later, says nothing of it.
    let (day, minute) = (json!({}), json!({"params": {"window_ms": 60_000}}));
    for (after, params, found) in [(1, &day, 1), (120_000, &day, 1), (120_000, &minute, 0)] {
        context.diagnostics = Arc::new(crate::diagnostics_findings::Events::at_test_time(
            NOW + after,
        ));
        let result = crate::diagnostics_findings::handle(Some(&context), params).await;
        let subc_client_rs::HandlerOutcome::Response(bytes) = result else {
            panic!("expected a diagnostics reply");
        };
        let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let findings: Vec<_> = reply["result"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["check"] == "restore_records_left_in_undo")
            .collect();
        assert_eq!(findings.len(), found, "{after} {params}");
        if found == 0 {
            continue;
        }
        assert_eq!(findings[0]["count"], 3);
        let summary = findings[0]["summary"].as_str().unwrap();
        assert!(
            summary.contains("1 chat, 1 memory, and 1 note"),
            "{summary}"
        );
        assert!(summary.contains("undo folder for 30 days"), "{summary}");
    }
}
