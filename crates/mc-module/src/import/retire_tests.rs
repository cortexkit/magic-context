use std::sync::Arc;

use cortexkit_role_compaction::{
    read::{Role, SessionRef},
    view::{Edit, EditOp, InsertAt, InsertedMessage, View},
};

use super::{
    list::ImportList,
    records,
    run::{FirstView, RunEngine, RunList, ViewInputs},
    wire::Request,
};
use crate::{
    agent_data::Journal,
    context_db::ContextDb,
    retire::{
        rows,
        tests::support_tests::{complete, opened, Listed, TestHost},
        Retire, REPEAT_AFTER,
    },
    store::Durable,
};

/// The chat id and the session ref that Third-Party Harnesses gives a chat it
/// installs (`testdata/thalamus-import-samples-v2.4`).
fn installed(reply: &[u8]) -> (String, String) {
    let reply: serde_json::Value = serde_json::from_slice(reply).unwrap();
    let field = |name: &str| {
        let value = &reply["result"]["installed"][name];
        value.as_str().unwrap().to_owned()
    };
    (field("session_id_new"), field("session_ref_new"))
}

#[tokio::test(start_paused = true)]
async fn a_retired_import_leaves_nothing_refuses_replay_and_can_come_as_a_new_chat() {
    imported_deleted_and_imported_again(Some("import-after-the-deletion")).await;
}

/// The key of an import is its source and its own id, so a deleted chat's
/// second import may have the id of the first.
#[tokio::test(start_paused = true)]
async fn a_deleted_chat_can_come_again_under_the_same_import_id() {
    imported_deleted_and_imported_again(None).await;
}

async fn imported_deleted_and_imported_again(second_import_id: Option<&str>) {
    const TEXT: &str = "Imported history that must not outlive retirement";
    const DIGEST: &str = "same decoded request";

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let engine = Arc::new(RunEngine {
        old_store_path: dir.path().join("context.db"),
        module: Arc::new(ContextDb::create_for_tests(&path).unwrap()),
        session_store: dir.path().join("sessions.db"),
        journal: Arc::new(Journal::in_memory()),
        copies: Default::default(),
    });
    let host = Arc::new(TestHost::new(
        rusqlite::Connection::open(&path).unwrap(),
        dir.path(),
    ));
    let Request::Run(mut request) = Request::decode(include_bytes!(
        "../../testdata/mc-import-v1/run.request.json"
    ))
    .unwrap() else {
        panic!("expected a run request")
    };
    request.list.messages = 0;
    (request.destination.session, request.destination.session_ref) = installed(include_bytes!(
        "../../testdata/thalamus-import-samples-v2.4/first-install.reply.json"
    ));
    let list = || async {
        Ok(RunList {
            list: ImportList {
                messages: vec![],
                newest: None,
                tag_floor: None,
            },
            opencode_db: None,
        })
    };
    let view = |_: ViewInputs<'_>| {
        Ok(FirstView {
            view: View::seal(
                1,
                vec![Edit::new(
                    1,
                    EditOp::Insert {
                        at: InsertAt::Start,
                        message: InsertedMessage::new("history", Role::User, vec![TEXT.into()]),
                    },
                )],
            ),
            durable: Durable {
                version: 1,
                ..Durable::default()
            },
            queued_drops_applied: 0,
        })
    };
    let bytes = engine
        .run(request.clone(), DIGEST.into(), list, view)
        .await
        .unwrap();
    assert!(std::str::from_utf8(&bytes).unwrap().contains(TEXT));
    assert_eq!(
        engine.load_reply(&request).await.unwrap().unwrap().bytes,
        bytes
    );

    let dest = &request.destination;
    let key = SessionRef::new(&dest.runner, &dest.harness, &dest.session);
    assert!(host.store.has_move_receipt(&key, DIGEST).unwrap());
    let listing = complete(
        vec![opened(
            &request.agent_id,
            &request.agent_id,
            &dest.harness,
            &dest.session,
        )],
        true,
    );
    let retire = Retire::new(Listed::with([listing]), Arc::clone(&host));
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;

    {
        let db = host.conn.lock().unwrap();
        assert_eq!(
            rows::decided(&db, &dest.session).unwrap().unwrap().0,
            "deleted"
        );
        assert!(records::reply(&db, &request).unwrap().is_none());
        let tombstone = records::find(&db, &request.source).unwrap().unwrap();
        assert_eq!(tombstone.state, "retired");
        assert_eq!(tombstone.source, request.source);
        assert_eq!(
            (
                &tombstone.target.runner,
                &tombstone.target.harness,
                &tombstone.target.session
            ),
            (&dest.runner, &dest.harness, &dest.session)
        );
    }
    assert!(host.store.load(&key).is_none());
    assert!(host
        .store
        .session_holders(&dest.session)
        .unwrap()
        .is_empty());
    let error = engine
        .run(
            request.clone(),
            DIGEST.into(),
            || async { panic!("retirement must refuse the run before reading the list") },
            |_| panic!("retirement must not rebuild a view"),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "chat_retired");

    // The old chat can come again, as a new one with an id of its own.
    let first = request.clone();
    if let Some(id) = second_import_id {
        request.import_id = id.into();
    }
    (request.destination.session, request.destination.session_ref) = installed(include_bytes!(
        "../../testdata/thalamus-import-samples-v2.4/second-install.reply.json"
    ));
    assert!(engine.load_reply(&request).await.unwrap().is_none());
    engine
        .run(request.clone(), DIGEST.into(), list, view)
        .await
        .unwrap();
    let record = records::find(&host.conn.lock().unwrap(), &request.source)
        .unwrap()
        .unwrap();
    assert_eq!(record.state, "done");
    assert_eq!(record.target.session, request.destination.session);
    assert_eq!(record.import_id, request.import_id);
    // A late repeat of the first import doesn't bring the deleted chat back.
    let error = engine.load_reply(&first).await.err().unwrap();
    assert_eq!(error.code, "chat_retired");
}

/// A project's removal deletes a chat without closing its id, so only the
/// record tells a late repeat of the first import from a new one.
#[test]
fn a_repeat_of_the_first_import_never_brings_the_deleted_chat_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap();
    let Request::Run(mut request) = Request::decode(include_bytes!(
        "../../testdata/mc-import-v1/run.request.json"
    ))
    .unwrap() else {
        panic!("expected a run request")
    };
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO mc_import_records (source_harness, source_session,
                 destination_harness, destination_session, state)
             VALUES (?1, ?2, ?3, ?4, 'retired')",
            [
                &request.source.harness,
                &request.source.session,
                &request.destination.harness,
                &request.destination.session,
            ],
        )
        .unwrap();
        let refused = records::retirement(conn, &request).unwrap_err();
        assert_eq!(refused.code, "chat_retired");
        let first = request.clone();
        request.destination.session = "second-chat".into();
        assert_eq!(records::retirement(conn, &request).unwrap(), None);

        // Deleting the second chat, too, leaves both ids refused.
        records::begin(conn, &request).unwrap();
        conn.execute("UPDATE mc_import_records SET state = 'retired'", [])
            .unwrap();
        for deleted in [&first, &request] {
            let refused = records::retirement(conn, deleted).unwrap_err();
            assert_eq!(refused.code, "chat_retired");
        }
        request.destination.session = "third-chat".into();
        assert_eq!(records::retirement(conn, &request).unwrap(), None);
    });
}
