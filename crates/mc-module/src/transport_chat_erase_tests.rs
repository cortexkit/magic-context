use super::*;
use crate::catalog::Preset;
use crate::preset::HistorySource;
use crate::retire::rows::{self, Role};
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
        let handler = Handler::new(Module::new(
            SubcRunnerClient::new(
                dir.path().join("unused.sock"),
                Arc::new(ChildScopes::new("test")),
            ),
            crate::pass::Settings::default(),
            Some(db),
            Some(store),
        ));
        let fixture = Self { _dir: dir, handler };
        fixture.seed(QUICK, Some(Preset::Session), HistorySource::CleanSlate);
        fixture.seed(HEAD, Some(Preset::Head), HistorySource::Primary);
        fixture
    }

    fn seed(&self, session: &str, preset: Option<Preset>, source: HistorySource) {
        let module = &self.handler.module;
        module
            .serving_store()
            .unwrap()
            .save(
                &key(session),
                &Durable {
                    preset: preset.map(|preset| preset.as_str().into()),
                    version: 3,
                    ..Durable::default()
                },
            )
            .unwrap();
        module.store_db().unwrap().with_connection(|conn| {
            conn.execute("INSERT INTO session_meta (session_id,harness,is_subagent) VALUES (?1,?2,?3)", params![session,HARNESS,source.column_value()]).unwrap();
            conn.execute("INSERT INTO tags (session_id,harness,message_id,type,tag_number) VALUES (?1,?2,'m1','text',1)", params![session,HARNESS]).unwrap();
            conn.execute("INSERT INTO message_history_fts (session_id,message_id,message_ordinal,role,content) VALUES (?1,'m1',1,'user',?2)", params![session, format!("Text from {session}")]).unwrap();
        });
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

    fn seed_archive(&self, session: &str) {
        self.handler.module.store_db().unwrap().with_connection(|conn| {
            for sql in [
                "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                 VALUES (?1,?2,1,1,1,'Summary','Text from the chat ' || replace(?1,'-',''),1)",
                "INSERT INTO notes(session_id,harness,type,content,created_at,updated_at)
                 VALUES (?1,?2,'session','A note from the chat',1,1)",
                "INSERT INTO historian_runs(session_id,harness,run_kind,status,created_at)
                 VALUES (?1,?2,'incremental','published',1)",
            ] {
                conn.execute(sql, params![session, HARNESS]).unwrap();
            }
            conn.execute(
                "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid)
                 SELECT session_id,message_ordinal,rowid FROM message_history_fts WHERE session_id=?1",
                [session],
            ).unwrap();
        });
        rusqlite::Connection::open(self._dir.path().join("sessions.db"))
            .unwrap()
            .execute(
                "INSERT INTO view_decisions(runner,harness,session,view_version,at_ms,record)
                 VALUES (?1,?2,?3,1,1,'{}')",
                params![key(session).runner, HARNESS, session],
            )
            .unwrap();
    }

    fn assert_archive_rows(&self, session: &str, expected: i64) {
        self.handler
            .module
            .store_db()
            .unwrap()
            .with_connection(|conn| {
                for table in [
                    "compartments",
                    "compartment_history_versions",
                    "notes",
                    "historian_runs",
                    "message_fts_rowid_map",
                ] {
                    let count: i64 = conn
                        .query_row(
                            &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                            [session],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(count, expected, "{table} for {session}");
                }
            });
        let view_count: i64 = rusqlite::Connection::open(self._dir.path().join("sessions.db"))
            .unwrap()
            .query_row(
                "SELECT count(*) FROM view_decisions WHERE session=?1",
                [session],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(view_count, expected, "view decisions for {session}");
    }

    fn stamp(&self, session: SessionRef, role: Role) {
        let stamp = rows::Row {
            session,
            agent_id: "alfonso".into(),
            role,
        };
        let db = self.handler.module.store_db().unwrap();
        assert!(db.with_connection(|conn| rows::insert(conn, &stamp, 1).unwrap()));
    }

    fn stamps(&self, session: &str) -> Vec<(String, String, String)> {
        self.handler
            .module
            .store_db()
            .unwrap()
            .with_connection(|conn| rows::stamps(conn, session).unwrap())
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
async fn chat_erase_succeeds_without_the_runner_and_queues_only_its_copies() {
    use crate::attribution::{Attribution, Purpose};
    use crate::module::side_chat_releases::drain;
    use mc_db::side_chats;

    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    let db = f.handler.module.store_db().unwrap();
    for (chat, project) in [(QUICK, "first"), (HEAD, "second")] {
        let parent = key(chat);
        let purpose = Purpose::summary(&parent, None, Some(project));
        let child = key(&format!("{chat}:mc-summary:turn"));
        assert!(Attribution {
            db,
            purpose: &purpose,
            deletion_fence: None
        }
        .record(&child));
        let purpose = Purpose::dream("task", Some(project));
        let child = key(&format!("mc-dream:{project}:0.0"));
        assert!(Attribution {
            db,
            purpose: &purpose,
            deletion_fence: None
        }
        .record(&child));
        db.with_connection(|conn| conn.execute(
            "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,?2,?3,1)",
            params![chat,HARNESS,project],
        ).unwrap());
    }
    assert_eq!(
        f.call(1, &request(QUICK)).await,
        json!({"result":{"erased":true}})
    );
    let now = crate::memory_writes::now_ms();
    let names = |at| {
        db.with_connection(|conn| {
            let mut names: Vec<_> = side_chats::due(conn, at, 20)
                .unwrap()
                .into_iter()
                .map(|release| release.chat.session)
                .collect();
            names.sort_unstable();
            names
        })
    };
    assert_eq!(
        names(now),
        ["mc-dream:first:0.0", "quick-chat:mc-summary:turn"]
    );
    let client = SubcRunnerClient::new(
        f._dir.path().join("missing.sock"),
        Arc::new(ChildScopes::new("test")),
    );
    drain(db, &client, || now).await.unwrap();
    assert!(names(now).is_empty());
    assert_eq!(
        names(now + 5_000),
        ["mc-dream:first:0.0", "quick-chat:mc-summary:turn"]
    );
    assert!(f.rows(HEAD).0.iter().all(Option::is_some));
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

async fn assert_subagent_is_erased(preset: Preset, stamped: bool) {
    let f = Fixture::new();
    let session = "delegated-chat";
    f.seed(session, Some(preset), HistorySource::Subagent);
    if stamped {
        f.stamp(key(session), Role::Delegated);
    }
    f.seed_archive(session);
    f.seed_archive(HEAD);
    let indexed = || {
        f.handler.module.store_db().unwrap().with_connection(|conn| {
        conn.query_row("SELECT count(*) FROM compartments_fts WHERE compartments_fts MATCH 'delegatedchat'", [], |row| row.get::<_, i64>(0)).unwrap()
    })
    };
    assert_eq!(indexed(), 1);
    assert!(f.rows(session).0.iter().all(Option::is_some));
    assert!(f.rows(session).1.is_some());
    f.assert_archive_rows(session, 1);
    let head_before = f.rows(HEAD);
    f.bind(1, "prefrontal").await;

    let request = request(session);
    assert_eq!(
        f.call(1, &request).await,
        json!({"result": {"erased": true}})
    );
    assert_eq!(f.rows(session), ([None, None, None], None));
    assert!(f.stamps(session).is_empty());
    f.assert_archive_rows(session, 0);
    assert_eq!(indexed(), 0);
    assert_eq!(f.rows(HEAD), head_before);
    f.assert_archive_rows(HEAD, 1);
    assert_eq!(
        f.call(1, &request).await,
        json!({"result": {"erased": false, "reason": "absent"}})
    );
}

#[tokio::test]
async fn chat_erase_removes_stamped_worker_chat_and_archive_rows() {
    assert_subagent_is_erased(Preset::Worker, true).await;
}

#[tokio::test]
async fn chat_erase_removes_reader_chat_and_archive_rows() {
    assert_subagent_is_erased(Preset::Reader, false).await;
}

#[tokio::test]
async fn chat_erase_keeps_the_stamp_if_the_final_context_delete_fails() {
    let f = Fixture::new();
    let session = "retry-worker";
    f.seed(session, Some(Preset::Worker), HistorySource::Subagent);
    f.stamp(key(session), Role::Delegated);
    let db = f.handler.module.store_db().unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER reject_marker_delete BEFORE DELETE ON session_meta
             WHEN OLD.session_id = 'retry-worker' BEGIN SELECT RAISE(ABORT, 'try again'); END;",
        )
        .unwrap()
    });
    f.bind(1, "prefrontal").await;

    let request = request(session);
    let reply = f.call(1, &request).await;
    assert_eq!(reply["error"]["code"], "store_unavailable", "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("try again"));
    assert_eq!(f.stamps(session).len(), 1);
    assert!(f.rows(session).0[0].is_some());

    db.with_connection(|conn| {
        conn.execute_batch("DROP TRIGGER reject_marker_delete")
            .unwrap()
    });
    assert_eq!(
        f.call(1, &request).await,
        json!({"result": {"erased": true}})
    );
    assert!(f.stamps(session).is_empty());
    assert_eq!(f.rows(session), ([None, None, None], None));
}

#[tokio::test]
async fn chat_erase_refuses_a_subagent_without_a_preset_and_conflicting_markers() {
    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    for (session, preset, source) in [
        ("preset-less", None, HistorySource::Subagent),
        ("head-subagent", Some(Preset::Head), HistorySource::Subagent),
        (
            "worker-primary",
            Some(Preset::Worker),
            HistorySource::Primary,
        ),
        (
            "reader-clean-slate",
            Some(Preset::Reader),
            HistorySource::CleanSlate,
        ),
    ] {
        f.seed(session, preset, source);
        let before = f.rows(session);
        assert_eq!(
            f.call(1, &request(session)).await["error"]["code"],
            "not_a_session",
            "{session}"
        );
        assert_eq!(f.rows(session), before);
    }
}

#[tokio::test]
async fn chat_erase_refuses_head_stamps_and_delegated_stamps_for_another_owner() {
    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    f.stamp(key(HEAD), Role::Head);
    for (session, stamp, role) in [
        ("worker-head-stamp", key("worker-head-stamp"), Role::Head),
        (
            "wrong-runner",
            SessionRef::new("thalamus", HARNESS, "wrong-runner"),
            Role::Delegated,
        ),
        (
            "wrong-harness",
            SessionRef::new("broca", "pi", "wrong-harness"),
            Role::Delegated,
        ),
    ] {
        f.seed(session, Some(Preset::Worker), HistorySource::Subagent);
        f.stamp(stamp, role);
    }
    for session in [HEAD, "worker-head-stamp", "wrong-runner", "wrong-harness"] {
        let before = f.rows(session);
        let stamps = f.stamps(session);
        assert_eq!(stamps.len(), 1, "{session}");
        assert_eq!(
            f.call(1, &request(session)).await["error"]["code"],
            "not_a_session",
            "{session}"
        );
        assert_eq!(f.rows(session), before);
        assert_eq!(f.stamps(session), stamps);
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
/// While content of the chat is left it is not gone, whatever the gate says.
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
    let left = f.call(1, &request(QUICK)).await;
    assert_eq!(left["error"]["code"], "store_unavailable", "{left}");
    assert_eq!(f.rows(QUICK), before);

    f.handler
        .module
        .store_db()
        .unwrap()
        .with_connection(|conn| assert!(rows::begin_delete(conn, QUICK, "agent", 1).unwrap()));
    f.handler.module.retire().unwrap().resume().await;
    assert_eq!(
        f.call(1, &request(QUICK)).await,
        json!({"result": {"erased": false, "reason": "absent"}})
    );
    assert_eq!(gate.retired(QUICK), Some(Retired::Deleted));
    assert_eq!(f.rows(QUICK), ([None, None, None], None));
}

/// A retire that failed three times gave up on the chat's delete, and its
/// text is still stored. The erase tries the delete once more: it says that
/// it failed while it fails, and that the chat is erased once it is.
#[tokio::test]
async fn chat_erase_tries_a_parked_delete_again_and_never_calls_it_gone() {
    use crate::agent_data::gate::Retired;
    let f = Fixture::new();
    f.bind(1, "prefrontal").await;
    let session = "parked-worker";
    f.seed(session, Some(Preset::Worker), HistorySource::Subagent);
    f.seed_archive(session);
    let module = &f.handler.module;
    let retire = module.retire().unwrap();
    let on_writer = |sql: &'static str| {
        crate::retire::on_writer(&retire.host, move |conn| {
            conn.execute_batch(sql).map_err(|error| error.to_string())
        })
    };
    // A temporary trigger on the connection that deletes: one stored in the
    // file is unknown to the build and would stop the delete before it starts.
    on_writer(
        "CREATE TEMP TRIGGER stuck BEFORE DELETE ON notes
         BEGIN SELECT RAISE(ABORT, 'the disk refused'); END;",
    )
    .await
    .unwrap();
    module
        .store_db()
        .unwrap()
        .with_connection(|conn| assert!(rows::begin_delete(conn, session, "agent", 1).unwrap()));
    for _ in 0..rows::PARK_AFTER {
        retire.resume().await;
    }
    let state = || {
        module
            .store_db()
            .unwrap()
            .with_connection(|conn| rows::decided(conn, session).unwrap().unwrap().0)
    };
    let notes = || {
        module.store_db().unwrap().with_connection(|conn| {
            conn.query_row(
                "SELECT count(*) FROM notes WHERE session_id = ?1",
                [session],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        })
    };
    assert_eq!(state(), "parked");
    assert_eq!(
        module.journal().gate().retired(session),
        Some(Retired::Deleted)
    );

    for _ in 0..2 {
        let refused = f.call(1, &request(session)).await;
        assert_eq!(refused["error"]["code"], "store_unavailable", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains("deletion failed"), "{message}");
        assert_eq!(state(), "parked");
        assert_eq!(notes(), 1);
    }

    on_writer("DROP TRIGGER temp.stuck").await.unwrap();
    assert_eq!(
        f.call(1, &request(session)).await,
        json!({"result": {"erased": true}})
    );
    assert_eq!(state(), "deleted");
    assert_eq!(notes(), 0);
    assert_eq!(f.rows(session), ([None, None, None], None));
    assert_eq!(
        f.call(1, &request(session)).await,
        json!({"result": {"erased": false, "reason": "absent"}})
    );
}

/// The saved state says the chat is a head, which may not be erased. When it
/// can't be read, nothing says so, and that is no permission.
#[tokio::test]
async fn chat_erase_waits_for_a_saved_state_that_cannot_be_read() {
    let f = Fixture::new();
    let session = "head-marked-as-subagent";
    f.seed(session, Some(Preset::Head), HistorySource::Subagent);
    f.bind(1, "prefrontal").await;
    let before = f.rows(session);
    let rename = |sql: &str| {
        rusqlite::Connection::open(f._dir.path().join("sessions.db"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    };
    rename("ALTER TABLE sessions RENAME TO sessions_hidden");
    let reply = f.call(1, &request(session)).await;
    assert_eq!(reply["error"]["code"], "store_unavailable", "{reply}");
    rename("ALTER TABLE sessions_hidden RENAME TO sessions");
    assert_eq!(f.rows(session), before);
}
