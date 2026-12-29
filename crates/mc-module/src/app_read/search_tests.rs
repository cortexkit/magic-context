//! `context.search` refusal codes and the search samples of
//! `mc-app-read-samples-v42`.

use super::tests::{fixture, replica};
use super::*;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};

const T: i64 = 1_700_000_000_000;
const RUNNER: &str = "thalamus-harness";
const HARNESS: &str = "opencode2";
const PHONE_HARNESS: &str = "fed-phone:sample-device";
const STORE_SENTENCE: &str = "The message search index could not be read.";
const EXPECTED_MARKDOWN_SNIPPET: &str =
    "- **bright** `lamp` κύμα 🌊 ```rust let compass = 1; ``` - second item";
const MARKDOWN_SOURCE: &str =
    "- **bright** `lamp` κύμα 🌊\n```rust\nlet compass = 1;\n```\n- second item";

fn hits_key() -> SessionRef {
    SessionRef::new(RUNNER, HARNESS, "s-hits")
}

fn markdown_key() -> SessionRef {
    SessionRef::new(RUNNER, HARNESS, "s-markdown")
}

fn pages_key() -> SessionRef {
    SessionRef::new(RUNNER, HARNESS, "s-pages")
}

fn entry(ordinal: u64, mid: &str, role: Role, at_ms: u64, text: &str) -> Entry {
    Entry::new(
        ordinal,
        mid,
        role,
        at_ms,
        vec![Part::new(
            "p",
            PartBody::Text {
                text: text.to_owned().into(),
            },
        )],
    )
}

fn hits_entries() -> Vec<Entry> {
    vec![
        entry(
            1,
            "hit-user-1",
            Role::User,
            1_700_000_000_100,
            "Amber compass sits on the quiet desk.",
        ),
        entry(
            2,
            "hit-assistant-1",
            Role::Assistant,
            1_700_000_000_200,
            "Amber compass rests on the wooden shelf.",
        ),
        entry(
            3,
            "hit-user-2",
            Role::User,
            1_700_000_000_300,
            "Amber compass lies beside the paper map.",
        ),
    ]
}

fn pages_entries() -> Vec<Entry> {
    (1..=57)
        .map(|i| {
            entry(
                i,
                &format!("page-{i:02}"),
                Role::Assistant,
                1_700_000_000_000 + i * 10,
                &format!("lantern {i:02} glows beside the harbor wall"),
            )
        })
        .collect()
}

struct SearchFixture {
    dir: tempfile::TempDir,
    snapshots: Vec<Snapshot>,
}

impl SearchFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db =
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        let hits = hits_key();
        let markdown = markdown_key();
        let pages = pages_key();
        let markdown_entries = vec![entry(
            1,
            "markdown-1",
            Role::Assistant,
            1_700_000_000_400,
            MARKDOWN_SOURCE,
        )];
        db.with_connection(|conn| {
            crate::search::messages::index(conn, HARNESS, &hits.session, &hits_entries())?;
            crate::search::messages::index(conn, HARNESS, &markdown.session, &markdown_entries)?;
            crate::search::messages::index(conn, HARNESS, &pages.session, &pages_entries())?;
            conn.execute(
                "UPDATE message_fts_rowid_map SET message_time_ms = NULL
                  WHERE session_id = ?1 AND message_ordinal = 2",
                params![&hits.session],
            )?;
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
        for key in [&hits, &markdown, &pages] {
            store.save_app_snapshot(&snapshot_for(key.clone())).unwrap();
        }
        let snapshots = [&hits, &markdown, &pages]
            .into_iter()
            .map(|key| snapshot_for(key.clone()))
            .collect();
        Self { dir, snapshots }
    }

    fn context_path(&self) -> PathBuf {
        self.dir.path().join("context.db")
    }

    fn replica(&self) -> Replica {
        self.replica_with_context(true)
    }

    fn replica_with_context(&self, with_context: bool) -> Replica {
        let conn = with_context.then(|| {
            Connection::open_with_flags(self.context_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap()
        });
        let mut replica = replica(conn);
        replica.snapshots.clear();
        for snapshot in &self.snapshots {
            replica
                .snapshots
                .insert(snapshot.key.clone(), snapshot.clone());
        }
        replica
    }

    fn read(&self, params: &Value) -> Result<Value, Refusal> {
        self.replica().read("context.search", params)
    }
}

fn snapshot_for(key: SessionRef) -> Snapshot {
    let mut snapshot = fixture();
    snapshot.key = key;
    snapshot.base = 1;
    snapshot.newest = match snapshot.key.session.as_str() {
        "s-hits" => 3,
        "s-markdown" => 1,
        _ => 57,
    };
    snapshot.compartments = Vec::new();
    snapshot.messages = BTreeMap::new();
    snapshot
}

fn hits_request() -> Value {
    json!({"query":"compass", "scope":{"session":hits_key()}, "sources":["message"]})
}

fn markdown_request() -> Value {
    json!({"query":"compass", "scope":{"session":markdown_key()}, "sources":["message"]})
}

fn page_request() -> Value {
    json!({"query":"lantern", "scope":{"session":pages_key()}, "sources":["message"]})
}

fn missing_session_request() -> Value {
    json!({"query":"compass", "scope":{"session":SessionRef::new(RUNNER, HARNESS, "s-absent")}, "sources":["message"]})
}

fn assert_store_unavailable(result: Result<Value, Refusal>) -> Refusal {
    let refusal = result.expect_err("a failed store read must refuse");
    assert_eq!(refusal.code, "store_unavailable", "{refusal:?}");
    assert_eq!(refusal.message, STORE_SENTENCE);
    assert_eq!(
        refusal.detail,
        Some(json!({"causes":[{"code":"search_unreadable","group":"disk"}]}))
    );
    refusal
}

fn assert_markdown_hit(result: &Value) {
    let hits = result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit["role"], "assistant");
    let snippet = hit["snippet"].as_str().unwrap();
    assert_eq!(snippet, EXPECTED_MARKDOWN_SNIPPET);
    // Byte offsets, not the character (39) or UTF-16 (40) index of `compass`.
    assert_eq!(hit["match_ranges"], json!([[46, 53]]));
    assert_eq!(&snippet[46..53], "compass");
    assert!(snippet[..46].contains("κύμα"));
    assert!(snippet[..46].contains("🌊"));
    assert!(snippet.starts_with("- "));
    assert!(snippet.contains("**bright**"));
    assert!(snippet.contains("`lamp`"));
    assert_eq!(snippet.matches("```").count(), 2);
}

fn assert_pages(first: &Value, second: &Value) {
    let first_hits = first["hits"].as_array().unwrap();
    let second_hits = second["hits"].as_array().unwrap();
    assert_eq!(first_hits.len(), 50);
    assert_eq!(second_hits.len(), 7);
    assert!(first["next_cursor"].is_string());
    assert!(second["next_cursor"].is_null());
    assert_eq!(first["complete"], true);
    assert_eq!(second["complete"], true);
    let first_ids: Vec<&str> = first_hits
        .iter()
        .map(|hit| hit["message_id"].as_str().unwrap())
        .collect();
    let second_ids: Vec<&str> = second_hits
        .iter()
        .map(|hit| hit["message_id"].as_str().unwrap())
        .collect();
    let expected_first: Vec<String> = (1..=50).map(|i| format!("page-{i:02}")).collect();
    let expected_second: Vec<String> = (51..=57).map(|i| format!("page-{i:02}")).collect();
    assert_eq!(first_ids, expected_first);
    assert_eq!(second_ids, expected_second);
    assert_eq!(first_hits[49]["ordinal"], 50);
    assert_eq!(second_hits[0]["ordinal"], 51);
}

#[test]
fn search_marks_a_page_incomplete_if_its_chat_has_unreadable_messages() {
    use mc_db::search_gaps::{self, Gap, Reason};

    let fixture = SearchFixture::new();
    let conn = Connection::open(fixture.context_path()).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let key = hits_key();
    crate::search::messages::test_support::delete_mapped(
        &tx,
        &crate::storage_name::StorageId::own(&key.session),
        1,
        2,
    )
    .unwrap();
    tx.execute(
        "DELETE FROM message_history_source WHERE session_id=?1 AND message_ordinal<=2",
        [&key.session],
    )
    .unwrap();
    search_gaps::append(
        &tx,
        &key.session,
        Gap {
            first: 1,
            through: 2,
            reason: Reason::Missing,
        },
    )
    .unwrap();
    // This chat has more hits than one page holds.
    search_gaps::append(
        &tx,
        &pages_key().session,
        Gap {
            first: 101,
            through: 120,
            reason: Reason::Damaged,
        },
    )
    .unwrap();
    tx.commit().unwrap();

    let reply = fixture.read(&hits_request()).unwrap();
    assert_eq!(reply["complete"], false);
    assert_eq!(reply["hits"].as_array().unwrap().len(), 1);
    assert_eq!(reply["hits"][0]["ordinal"], 3);
    let whole = fixture.read(&markdown_request()).unwrap();
    assert_eq!(whole["complete"], true);
    assert!(whole.get("cause").is_none(), "{whole}");

    let mut nothing_found = hits_request();
    nothing_found["query"] = json!("zoological");
    let mut samples = std::collections::BTreeMap::new();
    let mut second_page = page_request();
    second_page["cursor"] = fixture.read(&page_request()).unwrap()["next_cursor"].clone();
    for (name, params) in [
        ("hits", hits_request()),
        ("no-hits", nothing_found),
        ("page-1", page_request()),
        ("page-2", second_page),
    ] {
        let mut response = fixture.read(&params).unwrap();
        assert_eq!(response["cause"]["causes"][0]["code"], "messages_lost");
        response["as_of_ms"] = json!(1_700_000_000_000_u64);
        let sample = json!({
            "request": {"method": "context.search", "params": params},
            "response": response,
        });
        samples.insert(
            format!("{name}.json"),
            format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()).into_bytes(),
        );
    }
    let set = "testdata/mc-app-read-search-messages-lost-v1";
    super::tests::check_samples(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(set),
        samples,
    );
}

#[test]
fn search_store_failures_answer_store_unavailable() {
    let fixture = SearchFixture::new();
    let params = hits_request();

    let mut closed = fixture.replica_with_context(false);
    assert_store_unavailable(closed.read("context.search", &params));
    closed.context = Some(
        Connection::open_with_flags(fixture.context_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap(),
    );
    let recovered = closed.read("context.search", &params).unwrap();
    assert_eq!(recovered["hits"].as_array().unwrap().len(), 3);

    for shadow in [
        "CREATE TEMP TABLE message_history_index (session_id TEXT)",
        "CREATE TEMP TABLE message_history_source (session_id TEXT)",
        "CREATE TEMP TABLE compartments (session_id TEXT)",
        "CREATE TEMP TABLE message_fts_rowid_map AS SELECT session_id, fts_rowid FROM main.message_fts_rowid_map",
        "CREATE TEMP TABLE message_history_fts (session_id TEXT)",
    ] {
        let mut replica = fixture.replica();
        replica
            .context
            .as_ref()
            .unwrap()
            .execute_batch(shadow)
            .unwrap();
        assert_store_unavailable(replica.read("context.search", &params));
    }
}

/// A chat that switched harness takes its rows only up to the indexer's mark.
/// When the mark can't be read, the search refuses and doesn't find nothing.
#[test]
fn search_refuses_when_a_switched_chats_mark_cannot_be_read() {
    let mut fixture = SearchFixture::new();
    let went_on = SessionRef::new(RUNNER, HARNESS, "s-went-on");
    let writer = Connection::open(fixture.context_path()).unwrap();
    crate::storage_name::set(
        &writer,
        (HARNESS, "s-went-on"),
        &crate::storage_name::StorageName::own(HARNESS, "s-hits"),
    )
    .unwrap();
    // The switched chat has the same three messages under the earlier name.
    fixture.snapshots = vec![Snapshot {
        newest: 3,
        ..snapshot_for(went_on.clone())
    }];
    let mut params = hits_request();
    params["scope"]["session"] = json!(went_on);
    let found = fixture.read(&params).unwrap();
    assert_eq!(found["hits"].as_array().unwrap().len(), 3);

    let mut replica = fixture.replica();
    replica
        .context
        .as_ref()
        .unwrap()
        .execute_batch("CREATE TEMP TABLE message_history_index (session_id TEXT, harness TEXT)")
        .unwrap();
    assert_store_unavailable(replica.read("context.search", &params));
}

/// Trying again can't help a query of very many words, so it isn't refused
/// as a failed read.
#[test]
fn search_for_very_many_words_is_not_a_failed_read() {
    let fixture = SearchFixture::new();
    let mut params = hits_request();
    params["query"] = json!("zz ".repeat(1_300).trim());
    let result = fixture.read(&params).unwrap();
    assert_eq!(result["hits"], json!([]));
}

#[test]
fn search_markdown_match_ranges_are_utf8_bytes() {
    let fixture = SearchFixture::new();
    let result = fixture.read(&markdown_request()).unwrap();
    assert_markdown_hit(&result);
    assert_eq!(
        super::search::match_ranges("κύμα 🌊 needle", "needle"),
        vec![[14, 20]]
    );
}

#[test]
fn search_page_two_continues_from_first_cursor() {
    let fixture = SearchFixture::new();
    let mut params = page_request();
    let first = fixture.read(&params).unwrap();
    params["cursor"] = first["next_cursor"].clone();
    let second = fixture.read(&params).unwrap();
    assert_pages(&first, &second);
}

#[test]
fn search_refusals_keep_request_and_session_contract() {
    let fixture = SearchFixture::new();
    let mut params = page_request();
    let first = fixture.read(&params).unwrap();
    let cursor = first["next_cursor"].as_str().unwrap();
    let (identity, payload) = cursor.rsplit_once(':').unwrap();

    params["cursor"] = json!(format!("{identity}:50"));
    let old_offset = fixture.read(&params).unwrap_err();
    assert_eq!(old_offset.code, "cursor_invalid");
    assert_eq!(old_offset.message, "Search changed; restart the search.");
    assert_eq!(old_offset.detail, None);

    params["cursor"] = json!(format!("mca2:0000:{payload}"));
    let stale = fixture.read(&params).unwrap_err();
    assert_eq!(stale.code, "cursor_invalid", "stale search identity");
    assert_eq!(stale.detail, None);

    params["cursor"] = json!(50);
    let bad_type = fixture.read(&params).unwrap_err();
    assert_eq!(bad_type.code, "invalid_params");
    assert_eq!(bad_type.detail, Some(json!({"field":"cursor"})));

    let unknown = fixture.read(&missing_session_request()).unwrap_err();
    assert_eq!(unknown.code, "session_not_found");
    assert_eq!(unknown.message, "No session matches the reference.");
    assert_eq!(
        unknown.detail,
        Some(json!({"causes":[{"code":"chat_unknown","group":"not_found"}]}))
    );

    let mut no_runner = hits_request();
    no_runner["scope"]["session"] = json!({"harness":HARNESS, "session":"s-hits"});
    let runner_refusal = fixture.read(&no_runner).unwrap_err();
    assert_eq!(runner_refusal.code, "invalid_params");
    assert_eq!(runner_refusal.detail, Some(json!({"field":"runner"})));

    let mut empty_query = hits_request();
    empty_query["query"] = json!("");
    let query_refusal = fixture.read(&empty_query).unwrap_err();
    assert_eq!(query_refusal.code, "invalid_params");
    assert_eq!(query_refusal.detail, Some(json!({"field":"query"})));

    let mut wrong_sources = hits_request();
    wrong_sources["sources"] = json!(["memory"]);
    let sources_refusal = fixture.read(&wrong_sources).unwrap_err();
    assert_eq!(sources_refusal.code, "invalid_params");
    assert_eq!(sources_refusal.detail, Some(json!({"field":"sources"})));
}

/// Each page of a search checks that the chat is still the one the search
/// began with. A long chat's summaries are megabytes of text, so that check
/// must not read them.
#[test]
fn search_reads_no_text_of_the_chats_summaries() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let fixture = SearchFixture::new();
    let mut replica = fixture.replica();
    let columns = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let seen = Arc::clone(&columns);
    replica
        .context
        .as_mut()
        .unwrap()
        .authorizer(Some(move |context: AuthContext<'_>| {
            if let AuthAction::Read {
                table_name: "compartments",
                column_name,
            } = context.action
            {
                seen.lock().unwrap().insert(column_name.to_owned());
            }
            Authorization::Allow
        }))
        .unwrap();
    replica.read("context.search", &page_request()).unwrap();
    let columns = columns.lock().unwrap();
    assert!(
        columns.contains("session_id"),
        "the summaries were not asked"
    );
    for text in ["title", "content", "p1", "p2", "p3", "p4"] {
        assert!(!columns.contains(text), "read {text}: {columns:?}");
    }
}

#[test]
fn search_restarts_when_a_summary_comes_or_goes_and_not_when_one_is_reworded() {
    let fixture = SearchFixture::new();
    let writer =
        crate::sqlite_checkpoint::open_context(&fixture.context_path(), Default::default())
            .unwrap();
    let mut params = page_request();
    let begin = |params: &mut Value| {
        params["cursor"] = Value::Null;
        let first = fixture.read(params).unwrap();
        params["cursor"] = first["next_cursor"].clone();
        assert!(fixture.read(params).is_ok());
    };
    let restarts = |params: &Value| {
        let refusal = fixture.read(params).unwrap_err();
        assert_eq!(refusal.code, "cursor_invalid");
    };
    begin(&mut params);
    super::tests::insert_summary(&writer, "s-pages", 1);
    restarts(&params);

    begin(&mut params);
    writer
        .execute("UPDATE compartments SET content = 'Reworded'", [])
        .unwrap();
    assert!(fixture.read(&params).is_ok());

    // Another summary under the same number, as after an undo.
    writer.execute("DELETE FROM compartments", []).unwrap();
    super::tests::insert_summary(&writer, "s-pages", 1);
    restarts(&params);
}

fn pretty(value: &Value) -> Vec<u8> {
    format!("{}\n", serde_json::to_string_pretty(value).unwrap()).into_bytes()
}

fn direct_response(outcome: Result<Value, Refusal>) -> Value {
    match outcome {
        Ok(mut result) => {
            result["as_of_ms"] = json!(T);
            let bytes = reply_bytes("context.search", result).unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
        Err(refusal) => json!({"error": super::tests::without_read_causes(json!(refusal))}),
    }
}

fn direct_sample(name: &str, params: &Value, response: &Value) -> Vec<u8> {
    pretty(&json!({
        "name": name,
        "request": {"method": "context.search", "params": params},
        "response": response,
    }))
}

fn phone_sample(name: &str, route: &Value, params: &Value, response: &Value) -> Vec<u8> {
    pretty(&json!({
        "name": name,
        "request": {"method": "context.search", "params": params},
        "response": response,
        "route": route,
    }))
}

async fn phone_response(
    harness: &mut subc_client_rs::test_support::ModuleHarness,
    route: subc_client_rs::RouteHandle,
    params: &Value,
) -> Value {
    let request = json!({"method": "context.search", "params": params});
    let corr = harness
        .send_request(route, serde_json::to_vec(&request).unwrap())
        .await;
    let frame = harness.read_reply(route, corr).await;
    match frame.header.ty {
        subc_protocol::FrameType::Response => {
            let mut body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert!(body.get("result").is_some(), "{body}");
            body["result"]["as_of_ms"] = json!(T);
            body
        }
        subc_protocol::FrameType::Error => {
            let error: Value = serde_json::from_slice(&frame.body).unwrap();
            json!({"error": super::tests::without_read_causes(error)})
        }
        other => panic!("unexpected phone reply frame {other:?}"),
    }
}

/// The tagged sample set `mc-app-read-samples-v42`: every v41 JSON sample
/// byte for byte, plus `context.search` exchanges made by the real reader
/// over synthetic messages, including a phone's exchanges through the
/// module's real route handler (a `fed-phone:` caller relayed by Callosum).
///
/// Regenerate deliberately from the workspace root:
/// `MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib
/// app_read::search_tests::samples_v42 -- --exact`. Set the variable to an
/// output directory instead of `1` to write elsewhere.
#[tokio::test]
async fn samples_v42() {
    let fixture = SearchFixture::new();
    let hits_params = hits_request();
    let markdown_params = markdown_request();
    let mut page2_params = page_request();
    let page1_params = page_request();

    let hits = fixture.read(&hits_params).unwrap();
    let hits_resp = direct_response(Ok(hits.clone()));
    assert_eq!(hits["hits"].as_array().unwrap().len(), 3);
    assert_eq!(hits["hits"][0]["role"], "user");
    assert_eq!(hits["hits"][1]["role"], "assistant");
    assert_eq!(hits["hits"][2]["role"], "user");
    assert_eq!(hits["hits"][0]["at_ms"], json!(1_700_000_000_100_i64));
    assert!(hits["hits"][1]["at_ms"].is_null());
    assert_eq!(hits["hits"][2]["at_ms"], json!(1_700_000_000_300_i64));
    assert!(hits["next_cursor"].is_null());

    let markdown_resp = direct_response(Ok(fixture.read(&markdown_params).unwrap()));
    assert_markdown_hit(&markdown_resp["result"]);

    let page1 = fixture.read(&page1_params).unwrap();
    let page1_resp = direct_response(Ok(page1.clone()));
    page2_params["cursor"] = page1["next_cursor"].clone();
    assert_eq!(page2_params["cursor"], page1_resp["result"]["next_cursor"]);
    let page2_resp = direct_response(Ok(fixture.read(&page2_params).unwrap()));
    assert_pages(&page1_resp["result"], &page2_resp["result"]);

    let empty_params =
        json!({"query":"quokka", "scope":{"session":hits_key()}, "sources":["message"]});
    let empty_resp = direct_response(Ok(fixture.read(&empty_params).unwrap()));
    assert_eq!(empty_resp["result"]["hits"], json!([]));
    assert!(empty_resp["result"]["next_cursor"].is_null());

    let mut cursor_params = page_request();
    let (identity, _) = page1["next_cursor"]
        .as_str()
        .unwrap()
        .rsplit_once(':')
        .unwrap();
    cursor_params["cursor"] = json!(format!("{identity}:50"));
    let cursor_resp = direct_response(fixture.read(&cursor_params));
    assert_eq!(cursor_resp["error"]["code"], "cursor_invalid");

    let missing_session_params = missing_session_request();
    let missing_session_resp = direct_response(fixture.read(&missing_session_params));
    assert_eq!(missing_session_resp["error"]["code"], "session_not_found");

    let mut runner_missing_params = hits_request();
    runner_missing_params["scope"]["session"] = json!({"harness":HARNESS, "session":"s-hits"});
    let runner_missing_resp = direct_response(fixture.read(&runner_missing_params));
    assert_eq!(
        runner_missing_resp["error"]["detail"],
        json!({"field":"runner"})
    );

    let store_unavailable_refusal = assert_store_unavailable(
        fixture
            .replica_with_context(false)
            .read("context.search", &hits_params),
    );
    let store_unavailable_resp = direct_response(Err(store_unavailable_refusal));

    let mut query_invalid_params = hits_request();
    query_invalid_params["query"] = json!("");
    let query_invalid_resp = direct_response(fixture.read(&query_invalid_params));
    assert_eq!(query_invalid_resp["error"]["code"], "invalid_params");
    assert_eq!(
        query_invalid_resp["error"]["detail"],
        json!({"field":"query"})
    );

    // Callosum relays a phone's request to this module's management surface.
    // The caller's harness then starts with `fed-phone:`.
    let target = subc_protocol::RouteTarget::ManagementSurface {
        module_id: crate::MODULE_ID.into(),
    };
    let phone_route = json!({
        "target": target,
        "principal": "reserved:callosum",
        "harness": PHONE_HARNESS,
    });
    let db = crate::context_db::ContextDb::open(&fixture.context_path()).unwrap();
    let store = crate::store::Store::open(&fixture.dir.path().join("sessions.db")).unwrap();
    let module = crate::module::Module::new(
        crate::transport::SubcRunnerClient::new(
            fixture.dir.path().join("unused-phone-connection"),
            Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
        ),
        crate::pass::Settings::default(),
        Some(db),
        Some(store),
    );
    for snapshot in &fixture.snapshots {
        module.app_read().publish(snapshot.clone());
    }
    let handler = crate::transport::Handler::new(module);
    let mut harness =
        subc_client_rs::test_support::ModuleHarness::start(move |_| handler, []).await;
    let mut bind = subc_client_rs::RouteBindRequest::new(
        subc_client_rs::RouteHandle::detached(23, 1),
        subc_protocol::RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        },
        subc_protocol::BindIdentity::new(PHONE_HARNESS, "app"),
    );
    bind.principal = Some(subc_protocol::Principal::Reserved {
        module_id: "callosum".into(),
    });
    let route = harness.bind_route(bind).await;
    let fed_hits = phone_response(&mut harness, route, &hits_params).await;
    let fed_cursor = phone_response(&mut harness, route, &cursor_params).await;
    let fed_missing = phone_response(&mut harness, route, &missing_session_params).await;
    harness.shutdown().await;

    assert_eq!(fed_hits, hits_resp);
    assert_eq!(fed_cursor, cursor_resp);
    assert_eq!(fed_missing, missing_session_resp);

    let testdata = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let v41 = super::tests::tagged_json_samples(&testdata.join("mc-app-read-samples-v41"));
    assert_eq!(
        phone_route,
        serde_json::from_slice::<Value>(&v41["fed-phone-context-states.json"]).unwrap()["route"]
    );
    let v42 = super::tests::tagged_json_samples(&testdata.join("mc-app-read-samples-v42"));
    let tagged = |name: &str| serde_json::from_slice::<Value>(&v42[name]).unwrap();
    let mut page1_resp = page1_resp;
    for (cursor, sample) in [
        (
            &mut page1_resp["result"]["next_cursor"],
            &tagged("search-page-1.json")["response"]["result"]["next_cursor"],
        ),
        (
            &mut page2_params["cursor"],
            &tagged("search-page-2.json")["request"]["params"]["cursor"],
        ),
        (
            &mut cursor_params["cursor"],
            &tagged("search-cursor-invalid.json")["request"]["params"]["cursor"],
        ),
    ] {
        super::tests::with_tagged_stamp(cursor, sample);
    }
    let mut samples = v41.clone();
    for (name, params, response) in [
        ("search-hits", &hits_params, &hits_resp),
        ("search-markdown", &markdown_params, &markdown_resp),
        ("search-page-1", &page1_params, &page1_resp),
        ("search-page-2", &page2_params, &page2_resp),
        ("search-empty", &empty_params, &empty_resp),
        ("search-cursor-invalid", &cursor_params, &cursor_resp),
        (
            "search-session-not-found",
            &missing_session_params,
            &missing_session_resp,
        ),
        (
            "search-runner-missing",
            &runner_missing_params,
            &runner_missing_resp,
        ),
        (
            "search-store-unavailable",
            &hits_params,
            &store_unavailable_resp,
        ),
        (
            "search-query-invalid",
            &query_invalid_params,
            &query_invalid_resp,
        ),
    ] {
        assert!(samples
            .insert(
                format!("{name}.json"),
                direct_sample(name, params, response)
            )
            .is_none());
    }
    for (name, params, response) in [
        ("fed-phone-search-hits", &hits_params, &fed_hits),
        (
            "fed-phone-search-cursor-invalid",
            &cursor_params,
            &fed_cursor,
        ),
        (
            "fed-phone-search-session-not-found",
            &missing_session_params,
            &fed_missing,
        ),
    ] {
        assert!(samples
            .insert(
                format!("{name}.json"),
                phone_sample(name, &phone_route, params, response)
            )
            .is_none());
    }
    assert_eq!(samples.len(), v41.len() + 13);
    for (name, bytes) in &v41 {
        assert_eq!(&samples[name], bytes, "v41 sample changed: {name}");
    }
    super::tests::check_tagged_samples(&testdata, "v42", samples);
}
