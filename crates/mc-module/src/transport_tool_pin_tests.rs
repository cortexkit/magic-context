use super::*;
use cortexkit_role_tool_provider::call::{SchemaPin, ToolMajorPin};

struct Fixture {
    handler: Handler,
    route: Route,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db =
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let handler = Handler::new(Module::new(
            SubcRunnerClient::new(
                dir.path().join("unused-connection"),
                Arc::new(ChildScopes::new("test-pin")),
            ),
            crate::pass::Settings::default(),
            Some(db),
            None,
        ));
        let route = Route {
            session: SessionRef::new("runner", "test", "pin"),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        Self {
            handler,
            route,
            _dir: dir,
        }
    }

    async fn call(
        &self,
        name: &str,
        arguments: Value,
        pin: Option<&str>,
    ) -> Result<Value, Refusal> {
        let mut body = json!({"name": name, "arguments": arguments});
        if let Some(pin) = pin {
            body["schema_pin"] = json!(pin);
        }
        let body = serde_json::to_vec(&body).unwrap();
        self.handler
            .tool(&self.route, &body)
            .await
            .map(|reply| serde_json::from_slice(&reply).unwrap())
    }

    async fn note(&self, arguments: Value, pin: Option<&str>) -> Value {
        self.call("ctx_note", arguments, pin).await.unwrap()
    }

    fn catalog(&self) -> Value {
        serde_json::from_slice(
            &self
                .handler
                .module
                .catalog(None, &json!({"params": {}}))
                .unwrap(),
        )
        .unwrap()
    }
}

fn major_pin(name: &str, digest: impl Into<String>, major: u64) -> String {
    ToolMajorPin::new(name, digest, major).encode().unwrap()
}

fn note_entry(catalog: &Value) -> &Value {
    catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "ctx_note")
        .unwrap()
}

#[tokio::test]
async fn same_major_admits_a_different_digest_for_each_session_tool() {
    let fixture = Fixture::new();
    for tool in &crate::catalog::definition().tools {
        let pin = major_pin(&tool.name, "a".repeat(64), 1);
        let arguments = json!({});
        let ordinary = fixture.call(&tool.name, arguments.clone(), None).await;
        let versioned = fixture.call(&tool.name, arguments, Some(&pin)).await;
        match (ordinary, versioned) {
            (Ok(ordinary), Ok(versioned)) => assert_eq!(ordinary, versioned, "{}", tool.name),
            (Err(ordinary), Err(versioned)) => {
                assert_eq!(ordinary.code, versioned.code, "{}", tool.name)
            }
            pair => panic!(
                "{}: unpinned and same-major calls differ: {pair:?}",
                tool.name
            ),
        }
    }
}

#[tokio::test]
async fn major_refusal_uses_the_exact_call_pin_and_current_note_variant() {
    let fixture = Fixture::new();
    let catalog = fixture.catalog();
    let entry = note_entry(&catalog);
    assert!(entry["input_schema"]["properties"]
        .get("surface_condition")
        .is_none());
    let expected = major_pin("ctx_note", "b".repeat(64), 2);
    let current = major_pin("ctx_note", entry["schema_digest"].as_str().unwrap(), 1);
    let refusal = fixture
        .call("ctx_note", json!({"action":"read"}), Some(&expected))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "tool_major_changed");
    assert_eq!(
        refusal.detail,
        Some(json!({"tool":"ctx_note", "expected":expected, "current":current}))
    );
}

#[tokio::test]
async fn malformed_and_wrong_tool_tp2_pins_name_schema_pin() {
    let fixture = Fixture::new();
    for pin in [
        format!("tp2:ctx_note:{}:01", "b".repeat(64)),
        major_pin("ctx_memory", "b".repeat(64), 1),
    ] {
        let refusal = fixture
            .call("ctx_note", json!({"action":"read"}), Some(&pin))
            .await
            .unwrap_err();
        assert_eq!(refusal.code, "invalid_request");
        assert_eq!(refusal.detail, Some(json!({"field":"schema_pin"})));
    }
}

#[tokio::test]
async fn newer_argument_refusal_runs_no_write_and_preserves_legacy_argument_handling() {
    let fixture = Fixture::new();
    let tp2 = major_pin("ctx_note", "c".repeat(64), 1);
    let catalog = fixture.catalog();
    let entry = note_entry(&catalog);
    let tp1 = SchemaPin::new("ctx_note", entry["schema_digest"].as_str().unwrap(), 1)
        .encode()
        .unwrap();
    let write = json!({"action":"write", "content":"newer argument probe", "topic":"release"});
    let refused = fixture.note(write.clone(), Some(&tp2)).await;
    assert_eq!(refused["isError"], true);
    assert_eq!(refused["errorCode"], "invalid_arguments");
    assert_eq!(refused["content"][0]["text"], "ctx_note does not take \"topic\"; its arguments are action, content, filter, limit, note_ids, offset, surface_condition.");
    let read = json!({"action":"read"});
    assert!(!fixture
        .note(read.clone(), None)
        .await
        .to_string()
        .contains("newer argument probe"));

    // The smart-note field belonged to a shipped variant, and the unknown
    // null does not carry intent. Both go through the same note handler.
    let write_with_null = json!({"action":"write", "content":"same-major note", "topic":null, "surface_condition":"on release"});
    let accepted = fixture.note(write_with_null, Some(&tp2)).await;
    assert_ne!(accepted["isError"], true);
    assert!(fixture
        .note(read.clone(), None)
        .await
        .to_string()
        .contains("same-major note"));

    let legacy = fixture.note(write, Some(&tp1)).await;
    assert_ne!(legacy["isError"], true);
    assert!(fixture
        .note(read, None)
        .await
        .to_string()
        .contains("newer argument probe"));
}
