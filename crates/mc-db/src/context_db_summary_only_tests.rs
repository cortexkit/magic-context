use super::*;
use crate::context_db::{
    add_session_note_on, Change, NoteScope, ObservationSource, Obsolete, PrimerSource, Recall,
    ValidatedCompartment,
};
use crate::memory_levels::{NewRow, SUMMARY_ONLY_STAGE_KEY};

#[test]
fn summary_only_publication_refuses_a_fact_and_its_evidence_block() {
    let mut conn = ContextDb::fresh_in_memory();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id)
         VALUES ('pub', ?1, 'chat')",
        [SUMMARY_ONLY_STAGE_KEY],
    )
    .unwrap();
    let mut publication = Publication {
        send: Send {
            publication_id: "pub".into(),
            run_attempt: 1,
            stage_key: "send".into(),
            chunk: (1, 3),
        },
        project: SUMMARY_ONLY_STAGE_KEY.into(),
        session: "chat".into(),
        blocks: vec![PrintedBlock {
            role: "U".into(),
            start: 2,
            end: 2,
            parts: vec!["Evidence".into()],
            text_end: 0,
        }],
        candidates: vec![FactCandidate {
            category: "architecture".into(),
            content: "An anchored fact".into(),
            origin_compartment_index: Some(1),
            source_ranges: vec![FactSourceRange { start: 2, end: 2 }],
        }],
    };
    let result = commit(&tx, &publication, &[], &[(1, 3)], 1);
    assert!(
        matches!(result, Err(rusqlite::Error::ToSqlConversionFailure(error)) if error.is::<Unpublishable>())
    );

    // A caller cannot turn the send into a source of facts by naming a real project.
    publication.project = "pj-later".into();
    publication.candidates.clear();
    assert!(commit(&tx, &publication, &[], &[(1, 3)], 1).is_err());
    let counts = tx
        .query_row(
            "SELECT commit_order, (SELECT count(*) FROM memory_pending_facts),
                (SELECT count(*) FROM memory_fact_blocks) FROM memory_publications",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(counts, (None, 0, 0));
}

#[test]
fn the_store_refuses_a_memory_and_a_note_under_the_summary_only_key() {
    let mut conn = ContextDb::fresh_in_memory();
    let tx = conn.transaction().unwrap();
    let mut memory = NewRow {
        level: "project".into(),
        owner_id: "pj-real".into(),
        category_id: "swe:architecture".into(),
        origin_profile: None,
        source_ordinals_json: None,
        expiry: Default::default(),
    };
    let save = |project, memory: &NewRow| {
        crate::memory_writes::insert_memory(
            &tx,
            memory,
            project,
            "ARCHITECTURE",
            "Something to keep",
            "chat",
            "manual",
            None,
        )
    };
    assert!(save(SUMMARY_ONLY_STAGE_KEY, &memory).is_err());
    memory.owner_id = SUMMARY_ONLY_STAGE_KEY.into();
    assert!(save("pj-real", &memory).is_err());

    let mut scope = NoteScope {
        harness: "pi".into(),
        session: "chat".into(),
        project: Some(SUMMARY_ONLY_STAGE_KEY.into()),
    };
    assert!(add_session_note_on(&tx, &scope, "A note", None, 1).is_err());
    let rows = tx
        .query_row(
            "SELECT (SELECT count(*) FROM memories), (SELECT count(*) FROM notes)",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap();
    assert_eq!(rows, (0, 0));

    memory.owner_id = "pj-real".into();
    save("pj-real", &memory).unwrap();
    scope.project = None;
    add_session_note_on(&tx, &scope, "A chat note with no project is fine", None, 1).unwrap();
}

fn compartment() -> ValidatedCompartment {
    ValidatedCompartment {
        sequence: 1,
        start_message: 1,
        end_message: 3,
        start_message_id: "m1".into(),
        end_message_id: "m3".into(),
        title: "A chat".into(),
        content: "An example summary.".into(),
        p1: None,
        p2: None,
        p3: None,
        p4: None,
        importance: None,
        episode_type: None,
    }
}

#[test]
fn a_summary_that_returns_after_chat_deletion_cannot_publish() {
    use crate::{
        context_db::PublishFault,
        side_chats::{self, Fence, Scope},
    };
    use cortexkit_role_compaction::read::SessionRef;

    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let child = SessionRef::new("runner", "pi", "chat:mc-summary:turn");
    db.with_connection(|conn| {
        conn.execute_batch("INSERT INTO memory_publications(publication_id,project_path,source_session_id)
                 VALUES ('pub','pj-real','chat');
             INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,
                 stage,session_id,harness,carrier,state,request_json,started_at)
                 VALUES ('send','pj-real','pub',1,'turn_one','chat','pi','ck-mc:test','dispatched','{}',1);")?;
        let scope = Scope::Chat {harness:"pi",session:"chat"};
        let fence = Fence::capture(conn, &[scope])?;
        conn.execute("INSERT INTO attribution_facts(fact_id,body,recorded_at_ms,deletion_fence) VALUES ('fact',?1,1,?2)", params![
            serde_json::json!({"subject":{"kind":"session","session":child.session,"runner":child.runner,"harness":child.harness},
                "parent":{"session":"chat","harness":"pi"},"workload":"summary","project_id":"pj-real"}).to_string(),
            serde_json::to_string(&fence).unwrap(),
        ])?;
        let tx = conn.transaction()?;
        side_chats::deleted(&tx, &[scope], 2)?;
        tx.commit()?;
        let first = side_chats::due(conn, 2, 1)?.pop().unwrap();
        assert!(side_chats::settled(conn, &first)?);
        Ok::<_, rusqlite::Error>(())
    }).unwrap();
    let publication = Publication {
        send: Send {
            publication_id: "pub".into(),
            run_attempt: 1,
            stage_key: "send".into(),
            chunk: (1, 3),
        },
        project: "pj-real".into(),
        session: "chat".into(),
        blocks: Vec::new(),
        candidates: Vec::new(),
    };
    let result = db.publish_summaries_with_receipt(
        "pi",
        "chat",
        &[compartment()],
        Some(&publication),
        &Recall::default(),
        Obsolete::default(),
        Some((&child, "fact")),
        3,
    );
    assert!(matches!(result, Err(error) if error.fault == PublishFault::InputDeleted));
    db.with_connection(|conn| {
        let stored: (i64, String) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM compartments),
            (SELECT state FROM memory_stage_attempts WHERE stage_key='send')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, (0, "superseded".into()));
        let due = side_chats::due(conn, 3, 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].chat, child);
    });
}

#[test]
fn publishing_a_summary_only_send_does_not_count_as_project_activity() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    for (chat, project) in [("detached", SUMMARY_ONLY_STAGE_KEY), ("owned", "pj-real")] {
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES (?1,?2,?1)",
                [chat, project],
            )?;
            conn.execute(
                "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,
                    stage,session_id,harness,carrier,state,request_json,started_at)
                 VALUES (?1,?2,?1,1,'turn_one',?1,'pi','ck-mc:test','dispatched','{}',1)",
                [chat, project],
            )
        }).unwrap();
        let publication = Publication {
            send: Send {
                publication_id: chat.into(),
                run_attempt: 1,
                stage_key: chat.into(),
                chunk: (1, 3),
            },
            project: project.into(),
            session: chat.into(),
            blocks: Vec::new(),
            candidates: Vec::new(),
        };
        let saved = db
            .publish_summaries_with_receipt(
                "pi",
                chat,
                &[compartment()],
                Some(&publication),
                &Recall::default(),
                Obsolete::default(),
                None,
                10,
            )
            .unwrap();
        assert_eq!(saved.ids.len(), 1);
        let receipt: (String, i64, i64) = db.with_connection(|conn| {
            conn.query_row(
                "SELECT a.state, p.commit_order, (SELECT count(*) FROM memory_activity_ledger WHERE compartment_id = ?2)
                   FROM memory_stage_attempts a JOIN memory_publications p USING (publication_id)
                  WHERE a.stage_key = ?1",
                params![chat, saved.ids[0]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        }).unwrap();
        let is_project = project == "pj-real";
        assert_eq!(
            receipt,
            (
                "published".into(),
                if is_project { 2 } else { 1 },
                i64::from(is_project)
            )
        );
    }
}

#[test]
fn a_summary_only_change_wakes_neither_the_project_bus_nor_the_replica() {
    use std::{
        future::Future,
        sync::{mpsc, Arc},
        task::{Context, Poll, Waker},
    };

    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (wake, wakes) = mpsc::channel();
    db.wake_on_memory_changes(move |level, owner| {
        wake.send((level.to_owned(), owner.to_owned())).unwrap()
    });
    let (change, changes) = mpsc::channel();
    db.notify(move |reported| change.send(reported).unwrap());
    let replica = Arc::new(tokio::sync::Notify::new());
    db.wake_replica_on_memory_changes(Arc::clone(&replica));
    for change in [
        Change::project_memories(SUMMARY_ONLY_STAGE_KEY),
        Change::Notes {
            project: SUMMARY_ONLY_STAGE_KEY.into(),
            session: None,
        },
        Change::Dreamer {
            project: SUMMARY_ONLY_STAGE_KEY.into(),
        },
    ] {
        db.changed(change);
    }
    let mut woke_replica = std::pin::pin!(replica.notified());
    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(changes.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(woke_replica.as_mut().poll(&mut cx), Poll::Pending);

    let genuine = Change::project_memories("pj-real");
    db.changed(genuine.clone());
    assert_eq!(
        wakes.try_recv().unwrap(),
        ("project".into(), "pj-real".into())
    );
    assert_eq!(changes.try_recv().unwrap(), genuine);
    assert_eq!(woke_replica.as_mut().poll(&mut cx), Poll::Ready(()));
}

#[test]
fn recall_cannot_register_a_summary_only_project_or_give_it_memory() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let publish = |chat: &str, recall: &Recall| {
        db.publish_summaries_with_receipt(
            "pi",
            chat,
            &[compartment()],
            None,
            recall,
            Obsolete::default(),
            None,
            10,
        )
    };
    publish(
        "scope",
        &Recall {
            project: Some(SUMMARY_ONLY_STAGE_KEY.into()),
            ..Recall::default()
        },
    )
    .unwrap();
    publish(
        "owned",
        &Recall {
            project: Some("pj-real".into()),
            ..Recall::default()
        },
    )
    .unwrap();
    let projects = db
        .with_connection(|conn| {
            conn.prepare("SELECT project_path FROM session_projects ORDER BY project_path")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    assert_eq!(projects, ["pj-real"]);
    let observation = ObservationSource {
        category: "PREFERENCES".into(),
        content: "Prefers short replies.".into(),
        start_ordinal: 1,
        end_ordinal: 3,
        profile: None,
        project_id: Some(SUMMARY_ONLY_STAGE_KEY.into()),
        workspace_id: None,
    };
    assert!(publish(
        "observation",
        &Recall {
            observations: vec![observation],
            ..Recall::default()
        }
    )
    .is_err());
    let primer = PrimerSource {
        project: SUMMARY_ONLY_STAGE_KEY.into(),
        question: "Why?".into(),
        origin: Some(1),
        source_time: 1,
    };
    assert!(publish(
        "primer",
        &Recall {
            primer: Some(primer),
            ..Recall::default()
        }
    )
    .is_err());
    for chat in ["observation", "primer"] {
        assert!(
            db.compartments("pi", chat).unwrap().is_empty(),
            "the failed publication rolls back"
        );
    }
}

#[test]
fn neither_an_old_note_nor_an_explicit_owner_makes_summary_only_a_project() {
    use crate::memory_levels::{holds_project, refusal_code, Owner, Placer};
    let conn = ContextDb::fresh_in_memory();
    for project in [SUMMARY_ONLY_STAGE_KEY, "pj-real"] {
        conn.execute(
            "INSERT INTO notes(type,status,content,project_path,created_at,updated_at) VALUES ('session','active','An old note',?1,1,1)",
            [project],
        ).unwrap();
    }
    assert!(!holds_project(&conn, SUMMARY_ONLY_STAGE_KEY).unwrap());
    assert!(holds_project(&conn, "pj-real").unwrap());

    let placer = Placer {
        authority: None,
        ordinals: &[],
    };
    let owner = |id: &str| Owner {
        kind: "project".into(),
        id: id.into(),
    };
    let error = NewRow::decide(
        &placer,
        "pj-real",
        Some(&owner(SUMMARY_ONLY_STAGE_KEY)),
        "PROJECT_RULES",
    )
    .unwrap_err();
    assert_eq!(refusal_code(&error).as_deref(), Some("level_unavailable"));
    assert!(NewRow::decide(&placer, "pj-real", Some(&owner("pj-real")), "PROJECT_RULES").is_ok());
}
