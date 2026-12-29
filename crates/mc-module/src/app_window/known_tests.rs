use super::*;

const HARNESS: &str = "opencode2";

struct Fixture {
    _dir: tempfile::TempDir,
    module: Module<crate::transport::SubcRunnerClient>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let module = Module::new(
            crate::transport::SubcRunnerClient::new(
                dir.path().join("unused.sock"),
                Arc::new(crate::child_scopes::ChildScopes::new("test")),
            ),
            Settings::default(),
            Some(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap()),
            Some(crate::store::Store::open(&dir.path().join("sessions.db")).unwrap()),
        );
        Self { _dir: dir, module }
    }

    fn db(&self) -> &ContextDb {
        self.module.inner.db.as_ref().unwrap()
    }

    fn note(&self, session: &str, harness: &str) {
        self.db().with_connection(|conn| {
            conn.execute(
                "INSERT INTO notes(type,status,content,harness,session_id,project_path,created_at,updated_at)
                 VALUES ('session','active','private content',?1,?2,'pj-personal',1,1)",
                rusqlite::params![harness, session],
            ).unwrap();
        });
    }

    fn note_exists(&self, session: &str) -> bool {
        self.db().with_connection(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM notes WHERE session_id=?1)",
                [session],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        })
    }

    fn saved(&self, session: &str, preset: Preset) {
        self.module
            .serving_store()
            .unwrap()
            .save(
                &SessionRef::new("thalamus-harness", HARNESS, session),
                &crate::store::Durable {
                    preset: Some(preset.as_str().into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    fn saved_personal(&self, session: &str) {
        let stamp =
            crate::personal::tests::stamp(subc_protocol::scope::ScopeKind::Head, Some(true));
        self.module
            .serving_store()
            .unwrap()
            .save(
                &SessionRef::new(crate::route::PERSONAL_OWNER, HARNESS, session),
                &crate::store::Durable {
                    preset: Some(Preset::Head.as_str().into()),
                    chat_scope: Some(crate::route::ChatScope::from_stamp(&stamp)),
                    ..Default::default()
                },
            )
            .unwrap();
    }
}

#[tokio::test]
async fn personal_known_and_erase_require_a_saved_mark_without_an_agent_row() {
    let f = Fixture::new();
    for session in ["personal", "conflict", "unproven"] {
        f.note(session, HARNESS);
    }
    f.saved_personal("personal");
    f.saved_personal("conflict");
    f.db()
        .with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO session_agent(runner,harness,session,agent_id,role,first_seen_at)
         VALUES ('thalamus-harness','opencode2','conflict','agent-fixture','head',1);",
            )
        })
        .unwrap();
    f.saved("unproven", Preset::Head);
    assert_eq!(
        f.module.known_chats(page(None, 500)).await.unwrap()["sessions"],
        json!(["personal"])
    );
    for session in ["conflict", "unproven"] {
        assert_eq!(
            f.module
                .erase_personal_chat(for_chat(session))
                .await
                .unwrap(),
            json!({"erased":false,"reason":"absent"})
        );
        assert!(f.note_exists(session));
    }
    assert_eq!(
        f.module
            .erase_personal_chat(for_chat("personal"))
            .await
            .unwrap(),
        json!({"erased":true})
    );
    assert!(!f.note_exists("personal"));
}

fn for_chat(session: &str) -> Request {
    Request {
        harness: HARNESS.into(),
        session: session.into(),
    }
}

fn page(after: Option<&str>, limit: usize) -> KnownRequest {
    KnownRequest {
        harness: HARNESS.into(),
        after: after.map(str::to_owned),
        limit: Some(limit),
    }
}

fn certified(_host: &retire::ModuleHost, request: &Request) -> bool {
    request.harness == HARNESS && !request.session.starts_with("unproven-")
}

#[tokio::test]
async fn personal_erase_does_not_disclose_a_busy_unproven_chat() {
    let f = Fixture::new();
    let session = "busy-chat";
    f.note(session, HARNESS);
    let gate = f.module.journal().gate();
    assert!(gate.try_hold_erasing(session));

    let unproven = f.module.erase_personal_chat(for_chat(session)).await;
    let proven = f
        .module
        .erase_personal_for(for_chat(session), certified)
        .await;
    gate.release_erasing(session);

    assert_eq!(unproven.unwrap(), json!({"erased":false,"reason":"absent"}));
    assert_eq!(proven.unwrap_err().code, "chat_live");
    assert!(f.note_exists(session));
}

#[tokio::test]
async fn chat_known_leaves_out_fonsos_and_side_chats_even_with_a_certificate() {
    let f = Fixture::new();
    f.note("a-top", HARNESS);
    f.saved("s-unopened", Preset::Head);
    f.saved("f-worker", Preset::Worker);
    f.note("head:mc-summary:child", HARNESS);
    f.note("mc-dream:1:0.0", HARNESS);
    f.note("f-managed", HARNESS);
    f.note("unproven-top", HARNESS);
    f.note("from-another-harness", "pi");
    f.db()
        .with_connection(|conn| {
            conn.execute_batch(
                "INSERT INTO session_agent(runner,harness,session,agent_id,role,first_seen_at)
              VALUES ('thalamus-harness','opencode2','f-managed','agent_1','head',1);",
            )
        })
        .unwrap();
    let known = f
        .module
        .known_for(page(None, 500), certified)
        .await
        .unwrap();
    assert_eq!(
        known,
        json!({"schema":1,"sessions":["a-top","s-unopened"],"next":null})
    );
    assert_eq!(
        f.module.known_chats(page(None, 500)).await.unwrap()["sessions"],
        json!([])
    );
    assert_eq!(
        f.module
            .erase_personal_for(for_chat("f-managed"), certified)
            .await
            .unwrap(),
        json!({"erased":false,"reason":"absent"})
    );
    assert!(f.note_exists("f-managed"));
}

#[tokio::test]
async fn chat_known_cursor_survives_deleting_the_last_id_and_inserting_on_either_side() {
    let f = Fixture::new();
    for session in ["b", "d", "f", "g"] {
        f.note(session, HARNESS);
    }
    let first = f.module.known_for(page(None, 2), certified).await.unwrap();
    assert_eq!(first, json!({"schema":1,"sessions":["b","d"],"next":"d"}));
    f.db()
        .with_connection(|conn| {
            conn.execute_batch("DELETE FROM notes WHERE session_id IN ('b','d','f')")
        })
        .unwrap();
    f.note("a", HARNESS);
    f.note("e", HARNESS);
    let next = f
        .module
        .known_for(page(first["next"].as_str(), 2), certified)
        .await
        .unwrap();
    assert_eq!(next, json!({"schema":1,"sessions":["e","g"],"next":null}));
}

#[tokio::test]
async fn personal_erase_and_chat_known_require_the_same_certificate() {
    let f = Fixture::new();
    f.note("personal", HARNESS);
    f.note("unproven-top", HARNESS);
    f.note("mc-dream:1:0.0", HARNESS);
    let absent = json!({"erased":false,"reason":"absent"});
    assert_eq!(
        f.module
            .erase_personal_chat(for_chat("personal"))
            .await
            .unwrap(),
        absent
    );
    assert!(f.note_exists("personal"));
    for excluded in ["unproven-top", "mc-dream:1:0.0"] {
        assert_eq!(
            f.module
                .erase_personal_for(for_chat(excluded), certified)
                .await
                .unwrap(),
            absent
        );
        assert!(f.note_exists(excluded));
    }
    assert_eq!(
        f.module
            .known_for(page(None, 500), certified)
            .await
            .unwrap()["sessions"],
        json!(["personal"])
    );
    assert_eq!(
        f.module
            .erase_personal_for(for_chat("personal"), certified)
            .await
            .unwrap(),
        json!({"erased":true})
    );
    assert!(!f.note_exists("personal"));
    assert_eq!(
        f.module
            .known_for(page(None, 500), certified)
            .await
            .unwrap()["sessions"],
        json!([])
    );
    assert_eq!(
        f.module
            .erase_personal_for(for_chat("personal"), certified)
            .await
            .unwrap(),
        absent
    );
}
