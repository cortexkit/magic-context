//! The `mc-import/v1` contract for importing a Magic Context 0.49 store.

pub(crate) mod backend;
pub mod chat_copy;
pub mod check;
pub mod copies;
pub mod harness_map;
pub mod list;
pub mod old_store;
mod opencode1;
pub(crate) mod origins;
pub mod positions;
pub mod project;
mod project_tables;
pub mod projects;
mod records;
pub(crate) use records::{search_import_claims_destination, search_import_holds};
pub mod run;
pub mod scan;
pub mod service;
pub mod snapshot;
pub(crate) mod tables;
pub mod tags;
#[cfg(feature = "context-db-timing")]
#[doc(hidden)]
pub mod timing;
pub mod view;
pub mod wire;

pub const SERVICE_ID: &str = "mc-import/v1";
pub const IMPORT_SCAN: &str = "import.scan";
pub const IMPORT_PROJECTS: &str = "import.projects";
pub const IMPORT_CHECK: &str = "import.check";
pub const IMPORT_PROJECT: &str = "import.project";
pub const IMPORT_RUN: &str = "import.run";
/// The capability claim saying `import.project` takes `old_projects`. A caller
/// sends the member only to a module with this claim, because one from before
/// refuses it as unknown.
pub(crate) const OLD_PROJECTS_PROVIDES: &str = "import-old-projects/v1";
pub const OPS: [&str; 5] = [
    IMPORT_SCAN,
    IMPORT_PROJECTS,
    IMPORT_CHECK,
    IMPORT_PROJECT,
    IMPORT_RUN,
];

pub use harness_map::HARNESS_MAP;

#[cfg(test)]
mod retire_tests {
    use std::sync::Arc;

    use cortexkit_role_compaction::{
        read::{Role, SessionRef},
        view::{Edit, EditOp, InsertAt, InsertedMessage, View},
    };

    use super::{
        list::ImportList,
        records,
        run::{FirstView, RunEngine, RunList},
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

    #[tokio::test(start_paused = true)]
    async fn retiring_a_successful_import_erases_its_view_and_refuses_replay() {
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
        let bytes = engine
            .run(
                request.clone(),
                DIGEST.into(),
                || async {
                    Ok(RunList {
                        list: ImportList {
                            messages: vec![],
                            newest: None,
                            tag_floor: None,
                        },
                        opencode_db: None,
                    })
                },
                |_| {
                    Ok(FirstView {
                        view: View::seal(
                            1,
                            vec![Edit::new(
                                1,
                                EditOp::Insert {
                                    at: InsertAt::Start,
                                    message: InsertedMessage::new(
                                        "history",
                                        Role::User,
                                        vec![TEXT.into()],
                                    ),
                                },
                            )],
                        ),
                        durable: Durable {
                            version: 1,
                            ..Durable::default()
                        },
                        queued_drops_applied: 0,
                    })
                },
            )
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

        request.destination.session = "different-destination".into();
        let error = engine
            .load_reply(&request)
            .await
            .err()
            .expect("retired source refused");
        assert_eq!(error.code, "chat_retired");
    }
}
