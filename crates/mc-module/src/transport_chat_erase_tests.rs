use super::*;
use crate::preset::HistorySource;
use crate::store::{Durable, Store};
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::Path;

const QUICK: &str = "quick-chat";
const HEAD: &str = "alfonso-chat";
const MISSING: &str = "missing-chat";
const HARNESS: &str = "broca";

fn key(session: &str) -> SessionRef {
    SessionRef::new("broca", HARNESS, session)
}

struct Fixture {
    _dir: tempfile::TempDir,
    handler: Handler,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db =
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        for (session, preset, source) in [
            (
                QUICK,
                crate::catalog::Preset::Session,
                HistorySource::CleanSlate,
            ),
            (HEAD, crate::catalog::Preset::Head, HistorySource::Primary),
        ] {
            store
                .save(
                    &key(session),
                    &Durable {
                        preset: Some(preset.as_str().into()),
                        version: 3,
                        ..Durable::default()
                    },
                )
                .unwrap();
            db.with_connection(|conn| {
                conn.execute("INSERT INTO session_meta (session_id,harness,is_subagent) VALUES (?1,?2,?3)", params![session,HARNESS,source.column_value()]).unwrap();
                conn.execute("INSERT INTO tags (session_id,harness,message_id,type,tag_number) VALUES (?1,?2,'m1','text',1)", params![session,HARNESS]).unwrap();
                conn.execute("INSERT INTO message_history_fts (session_id,message_id,message_ordinal,role,content) VALUES (?1,'m1',1,'user',?2)", params![session, format!("Text from {session}")]).unwrap();
            });
        }
        let handler = Handler::new(Module::new(
            SubcRunnerClient::new(
                dir.path().join("unused.sock"),
                Arc::new(ChildScopes::new("test")),
            ),
            crate::pass::Settings::default(),
            Some(db),
            Some(store),
        ));
        Self { _dir: dir, handler }
    }

    async fn bind(&self, channel: u16, caller: &str) -> BindDecision {
        let mut request = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(channel, 1),
            RouteTarget::ManagementSurface {
                module_id: crate::MODULE_ID.into(),
            },
            BindIdentity::new("", ""),
        );
        request.principal = Some(Principal::Reserved {
            module_id: caller.into(),
        });
        self.handler.on_bind(&request).await
    }

    async fn call(&self, channel: u16, body: &Value) -> Value {
        let wire = serde_json::to_vec(body).unwrap();
        let outcome = self
            .handler
            .routed(
                channel,
                &wire,
                crate::user_commands::delete_approval::Check::NoRoute,
            )
            .await
            .unwrap();
        match outcome {
            HandlerOutcome::Response(reply) => serde_json::from_slice(&reply).unwrap(),
            HandlerOutcome::Error { code, message } => {
                json!({"error": {"code": code, "message": message}})
            }
            HandlerOutcome::ErrorWithDetail {
                code,
                message,
                detail,
            } => json!({"error": {"code": code, "message": message, "detail": detail}}),
            _ => panic!("chat.erase must answer the management call"),
        }
    }

    fn rows(&self, session: &str) -> ([Option<String>; 3], Option<Durable>) {
        let module = &self.handler.module;
        let context = module.store_db().unwrap().with_connection(|conn| {
            [
                "SELECT json_array(harness,is_subagent,tags_version) FROM session_meta WHERE session_id=?1",
                "SELECT json_array(harness,message_id,type,tag_number) FROM tags WHERE session_id=?1",
                "SELECT json_array(message_id,message_ordinal,role,content) FROM message_history_fts WHERE session_id=?1",
            ].map(|sql| conn.query_row(sql, [session], |row| row.get(0)).optional().unwrap())
        });
        (context, module.serving_store().unwrap().load(&key(session)))
    }
}

fn request(session: &str) -> Value {
    json!({"method": "chat.erase", "params": {"harness": HARNESS, "session": session}})
}

fn samples_output() -> Option<PathBuf> {
    std::env::var_os("MC_CHAT_ERASE_SAMPLES_OUT").map(Into::into)
}

fn fixture_bytes(name: &str, body: Value, response: &Value) -> Vec<u8> {
    let value = json!({"caller": "reserved:prefrontal", "name": name, "request": body, "response": response});
    let mut bytes = serde_json::to_vec_pretty(&value).unwrap();
    bytes.push(b'\n');
    bytes
}

#[tokio::test]
async fn chat_erase_records_real_handler_samples_and_leaves_the_head_untouched() {
    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    let head_before = f.rows(HEAD);
    assert!(f.rows(QUICK).0.iter().all(Option::is_some));

    let gate = f.handler.module.journal().gate();
    assert!(gate.try_hold_erasing(QUICK));
    let live = f.call(1, &request(QUICK)).await;
    assert_eq!(live["error"]["code"], "chat_live");
    assert_eq!(live["error"]["detail"]["retryable"], true);
    gate.release_erasing(QUICK);

    let erased = f.call(1, &request(QUICK)).await;
    assert_eq!(erased, json!({"result": {"erased": true}}));
    assert_eq!(f.rows(QUICK), ([None, None, None], None));
    assert_eq!(f.rows(HEAD), head_before);
    let absent = f.call(1, &request(MISSING)).await;
    assert_eq!(
        absent,
        json!({"result": {"erased": false, "reason": "absent"}})
    );
    assert_eq!(f.call(1, &request(QUICK)).await, absent);

    let head = f.call(1, &request(HEAD)).await;
    assert_eq!(head["error"]["code"], "not_a_session", "{head}");
    assert!(head["error"].get("detail").is_none());
    assert_eq!(f.rows(HEAD), head_before);

    let out = samples_output();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-chat-erase-v1");
    let mut sums = String::new();
    for (name, session, response) in [
        ("absent", MISSING, absent),
        ("chat_live", QUICK, live),
        ("erased", QUICK, erased),
        ("not_a_session", HEAD, head),
    ] {
        let file = format!("{name}.json");
        let bytes = fixture_bytes(name, request(session), &response);
        sums.push_str(&format!("{:x}  {file}\n", Sha256::digest(&bytes)));
        if let Some(out) = &out {
            std::fs::create_dir_all(out).unwrap();
            std::fs::write(out.join(&file), &bytes).unwrap();
        } else {
            assert_eq!(bytes, std::fs::read(root.join(&file)).unwrap(), "{file}");
        }
    }
    if let Some(out) = out {
        std::fs::write(out.join("SHA256SUMS"), sums).unwrap();
    } else {
        assert_eq!(
            sums,
            std::fs::read_to_string(root.join("SHA256SUMS")).unwrap()
        );
    }
}

#[tokio::test]
async fn chat_erase_refuses_other_callers_and_conflicting_harnesses() {
    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    f.bind(2, "astrocyte").await;
    assert_eq!(
        f.call(2, &request(QUICK)).await["error"]["code"],
        "caller_forbidden"
    );
    let before = f.rows(QUICK);
    f.handler
        .module
        .serving_store()
        .unwrap()
        .save(
            &SessionRef::new("thalamus", "pi", QUICK),
            &Durable {
                preset: Some(crate::catalog::Preset::Head.as_str().into()),
                ..Durable::default()
            },
        )
        .unwrap();
    assert_eq!(
        f.call(1, &request(QUICK)).await["error"]["code"],
        "not_a_session"
    );
    assert_eq!(f.rows(QUICK), before);
}

#[tokio::test]
async fn chat_erase_refuses_even_a_same_key_delegated_agent_stamp() {
    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    let before = f.rows(QUICK);
    let db = f.handler.module.store_db().unwrap();
    let holder = crate::retire::rows::Row {
        session: key(QUICK),
        agent_id: "alfonso".into(),
        role: crate::retire::rows::Role::Delegated,
    };
    assert!(db.with_connection(|conn| crate::retire::rows::insert(conn, &holder, 1).unwrap()));
    assert_eq!(
        f.call(1, &request(QUICK)).await["error"]["code"],
        "not_a_session"
    );
    assert_eq!(f.rows(QUICK), before);
    assert_eq!(
        db.with_connection(|conn| crate::retire::rows::stamps(conn, QUICK).unwrap())
            .len(),
        1
    );
}

/// A chat id a retire holds: while it is being deleted the erase stays
/// retryable, because the retire finishes that delete itself; once the
/// retire deleted it the chat is gone, so the erase answers absent instead
/// of answering chat_live, which would ask for a retry that can never succeed.
#[tokio::test]
async fn chat_erase_on_a_chat_id_a_retire_holds_closed() {
    use crate::agent_data::gate::Retired;
    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    let before = f.rows(QUICK);
    let gate = f.handler.module.journal().gate();

    gate.hold_retired(QUICK, Retired::Deleting);
    let deleting = f.call(1, &request(QUICK)).await;
    assert_eq!(deleting["error"]["code"], "chat_live");
    assert_eq!(deleting["error"]["detail"]["retryable"], true);
    // The erase took no hold of its own: the retire still holds the id.
    assert_eq!(gate.retired(QUICK), Some(Retired::Deleting));
    assert_eq!(f.rows(QUICK), before);

    gate.hold_retired(QUICK, Retired::Deleted);
    assert_eq!(
        f.call(1, &request(QUICK)).await,
        json!({"result": {"erased": false, "reason": "absent"}})
    );
    assert_eq!(gate.retired(QUICK), Some(Retired::Deleted));
    assert_eq!(f.rows(QUICK), before);
}
