use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupAnswer, SetupRequest},
};
use std::path::{Path, PathBuf};

struct Fixture {
    dir: tempfile::TempDir,
    context: PathBuf,
    state: PathBuf,
    old: SessionRef,
    request: MoveRequest,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("context.db");
        let state = dir.path().join("sessions.db");
        let old = SessionRef::new("source-runner", "opencode2", "shared");
        ContextDb::create_for_tests(&context).unwrap();
        Store::open(&state)
            .unwrap()
            .save(
                &old,
                &crate::store::Durable {
                    version: 5,
                    ..Default::default()
                },
            )
            .unwrap();
        Self {
            dir,
            context,
            state,
            old,
            request: compat_tests::runner_only_request(),
        }
    }

    fn run(&self) -> Result<Moved, String> {
        move_in(
            ContextDb::open(&self.context).unwrap(),
            &Store::open(&self.state).unwrap(),
            &crate::pass::Settings::default().into(),
            &self.request,
        )
    }

    fn setup(&self) -> (SetupAnswer, SetupAnswer) {
        let module = crate::module::Module::new(
            crate::transport::SubcRunnerClient::new(
                self.dir.path().join("unused-connection"),
                std::sync::Arc::new(crate::child_scopes::ChildScopes::new("test")),
            ),
            crate::pass::Settings::default(),
            Some(ContextDb::open(&self.context).unwrap()),
            Some(Store::open(&self.state).unwrap()),
        );
        let setup = |session| {
            module
                .setup(
                    crate::route::Route {
                        session,
                        project: None,
                        workdir: None,
                        agent_id: None,
                    },
                    SetupRequest::new(
                        "head",
                        ModelRef::new("test", "model"),
                        100_000,
                        1_000,
                        ProviderRules::new(SignedParts::None, EditCost::Suffix),
                        vec![],
                        10,
                    ),
                )
                .unwrap()
        };
        (setup(self.old.clone()), setup(self.request.session.clone()))
    }
}

fn append(path: &Path) {
    let mut conn = Connection::open(path).unwrap();
    let entry = Entry::new(
        1,
        "same-1",
        Role::User,
        1,
        vec![Part::new(
            "text",
            PartBody::Text {
                text: "A searchable message".into(),
            },
        )],
    );
    crate::search::messages::index(&mut conn, "opencode2", "shared", &[entry]).unwrap();
    assert_eq!(
        crate::search::messages::watermark(&conn, "shared").unwrap(),
        1
    );
}

#[test]
fn runner_only_move_leaves_pi_settled_at_rows_unchanged() {
    use crate::retire::tests::fixture_tests::{pi_settled_at_rows, seed_pi_settled_at};

    let fixture = Fixture::new();
    let conn = Connection::open(&fixture.context).unwrap();
    let expected = seed_pi_settled_at(&conn, &fixture.old.session);
    let moved = fixture.run().unwrap();
    assert!(!moved.source_advanced && moved.late_source_rows.is_empty());
    assert_eq!(pi_settled_at_rows(&conn), expected);
}

#[tokio::test]
async fn runner_only_move_refuses_search_rows_before_start_and_after_replay() {
    let control = Fixture::new();
    append(&control.context);
    assert_eq!(
        control.run().unwrap_err(),
        "target_exists: message_history_index already holds rows under opencode2/shared"
    );

    let fixture = Fixture::new();
    // Setup admission is synchronous; its worker jobs do not run on this
    // current-thread runtime while the test checks the offline command.
    assert_eq!(fixture.setup(), (SetupAnswer::Ready, SetupAnswer::Ready));
    let path = fixture.context.clone();
    INTERLEAVE.with_borrow_mut(|hook| {
        *hook = Some(("rekey/trigger_metadata", Box::new(move || append(&path))))
    });
    // A runner-only move can save destination state and still refuse. The
    // move should either finish or refuse without changing either store.
    let refused = fixture.run().unwrap_err();
    assert!(
        refused.starts_with(
            "move_source_changed: shared: 1 rows appeared or changed in message_history_index"
        ),
        "{refused}"
    );
    let conn = Connection::open(&fixture.context).unwrap();
    let store = Store::open(&fixture.state).unwrap();
    assert!(store.has_rows(&fixture.old).unwrap());
    assert!(store.has_rows(&fixture.request.session).unwrap());
    assert!(
        crate::move_batches::record(&conn, &fence_key("opencode2", "shared"))
            .unwrap()
            .is_none()
    );
    let key = super::super::runner::progress_key("opencode2", "shared");
    let progress = crate::move_batches::record(&conn, &key).unwrap().unwrap();
    assert_eq!(progress["state"], "done");
    assert_eq!(progress["next"], progress["batches"]);
    assert_eq!(
        crate::move_batches::saved_unit_count(&conn, &key).unwrap(),
        0
    );
    assert_eq!(fixture.setup(), (SetupAnswer::Ready, SetupAnswer::Ready));
    let rows = conn.prepare("SELECT message_id,message_ordinal FROM message_history_fts WHERE session_id='shared' AND message_history_fts MATCH 'searchable' ORDER BY rowid").unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(rows, [("same-1".into(), 1)]);
    assert_eq!(
        crate::search::messages::watermark(&conn, "shared").unwrap(),
        1
    );
    assert_eq!(fixture.run().unwrap_err(), refused);
}
