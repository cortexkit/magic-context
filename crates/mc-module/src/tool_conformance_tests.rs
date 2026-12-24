//! The published kit runs against real bound Handler dispatch, in-process.
//! The adapter requires each supported case to pass, including the live
//! `tool-catalog-tools/v1` and `tool-catalog-direct/v1` probes:
//! user_commands_catalog; role_describe_{shape,cacheable};
//! catalog_{schemas_flat,schemas_portable,reply_valid,modes_valid,
//! emits_events_boolean,schema_digest_stable,digest_only,
//! unknown_preset_refused,listed_presets_served,notice_templates,
//! tools_narrowed,tools_refused,direct_narrowed,direct_refused};
//! system_text_{digests_match_text,preflight_digest_stable,facts_legacy_omitted};
//! terminal_frame_on_{success,refusal}; call_key_{malformed_refused,
//! well_formed_accepted}; schema_pin_{current_accepted,malformed_refused};
//! tool_versions_{older_minor_accepted,newer_minor_argument_refused,
//! different_major_refused,malformed_pin_refused,shipped_tp1_admitted};
//! fork_calls_honour_marker.
//!
//! The skipped cases include every reply_custody_* case; user_commands_{
//! reply,repeat,codemode_refused,flow_refused,accepted_late};
//! call_mode_matches_catalog; catalog_{capability_filter_matches_describe,
//! filter_preserves_plan_item,model_malformed_refused,filter_model_refused,
//! disabled_tool_absent}; system_text_preset_optional_served;
//! system_text_facts_{accepted,malformed_refused}, because this provider
//! does not declare system-text-facts/v1; its text uses module-owned facts;
//! call_disabled_tool_refused_by_name; tool_result_{v1_valid,
//! legacy_route_unchanged,held_reply_route_gating}; terminal_frame_on_cancel;
//! every withdraw_* (9), late_results_* (3), and crash_* (2).
//! The inapplicable cases cover session notices, default system text, stop
//! sessions, call yield, and held release. The provider either doesn't declare
//! the capability or this adapter doesn't supply a fixture. No skipped or
//! inapplicable case counts as a pass. Each test prints the full case list.
//! Transport and crash conformance are
//! not covered here; the wire suite and daemon tests cover transport.

use super::*;
use cortexkit_role_tool_provider_conformance::harness::{
    Harness, HarnessError, KillPoint, KillReport, PointDeclaration, RouteStamp, Trigger,
};
use cortexkit_role_tool_provider_conformance::{
    run_suite, CallSpec, Capability, CaseOutcome, Exchange, InitialToolVersionFixture,
    MinorVersionProbe, ObservedFrame, RouteFailure, ScopedPrincipals, SuiteVerdict,
    ToolProviderSubject, ToolRoute, CASES,
};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::atomic::{AtomicU16, Ordering},
};

struct Subject {
    preset: &'static str,
    compacting: bool,
}

struct Instance {
    handler: Arc<Handler>,
    next_channel: AtomicU16,
    /// The instance's `context.db`, read on a connection of its own for the
    /// fork probe's observable state.
    db: std::path::PathBuf,
}

struct TestRoute {
    handler: Arc<Handler>,
    channel: u16,
}

#[async_trait]
impl Harness for Subject {
    type Handle = Instance;
    type Route = TestRoute;

    fn declared_points(&self) -> Vec<PointDeclaration> {
        Vec::new()
    }

    async fn spawn(&self, state_root: &Path) -> Result<Instance, HarnessError> {
        std::fs::create_dir_all(state_root).map_err(|e| HarnessError::new(e.to_string()))?;
        let path = state_root.join("context.db");
        let db =
            crate::context_db::ContextDb::create_for_tests(&path).map_err(HarnessError::new)?;
        let client = SubcRunnerClient::new(
            state_root.join("unused-connection-file"),
            Arc::new(ChildScopes::new("ck-mc-test")),
        );
        Ok(Instance {
            handler: Arc::new(Handler::new(Module::new(
                client,
                crate::pass::Settings::default(),
                Some(db),
                None,
            ))),
            next_channel: AtomicU16::new(1),
            db: path,
        })
    }

    async fn route(
        &self,
        instance: &Instance,
        stamp: &RouteStamp,
    ) -> Result<TestRoute, HarnessError> {
        let channel = instance.next_channel.fetch_add(1, Ordering::Relaxed);
        let mut bind = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(channel, 1),
            RouteTarget::ToolProvider {
                module_id: crate::MODULE_ID.into(),
            },
            BindIdentity::new("test", "conformance-session"),
        );
        bind.principal = Some(Principal::Reserved {
            module_id: stamp.principal.strip_prefix("reserved:").unwrap().into(),
        });
        bind.role_versions = Some(std::collections::BTreeMap::from([(
            TOOL_ROLE.0.into(),
            TOOL_ROLE.1.into(),
        )]));
        instance.handler.on_bind(&bind).await;
        if !instance
            .handler
            .bound
            .lock()
            .unwrap()
            .contains_key(&channel)
        {
            return Err(HarnessError::new("real handler refused tool route"));
        }
        Ok(TestRoute {
            handler: instance.handler.clone(),
            channel,
        })
    }

    async fn kill_at(
        &self,
        _: Instance,
        _: &KillPoint,
        _: Trigger<'_>,
    ) -> Result<KillReport, HarnessError> {
        Err(HarnessError::new(
            "in-process catalog adapter has no kill points",
        ))
    }

    async fn restart(&self, _: &Path) -> Result<Instance, HarnessError> {
        Err(HarnessError::new(
            "in-process catalog adapter has no restart",
        ))
    }
}

#[async_trait]
impl ToolRoute for TestRoute {
    async fn request(&self, body: Value) -> Result<Exchange, RouteFailure> {
        let bytes = serde_json::to_vec(&body).unwrap();
        let frame = match self.handler.dispatch(self.channel, &bytes).await {
            Ok(bytes) => ObservedFrame::Response(
                serde_json::from_slice(&bytes).map_err(|e| RouteFailure::new(e.to_string()))?,
            ),
            Err(error) => {
                let mut body = subc_protocol::ErrorBody::new(error.code, error.message);
                body.detail = error.detail;
                ObservedFrame::Error(body)
            }
        };
        Ok(Exchange {
            frames: vec![frame],
        })
    }

    async fn request_then_cancel(&self, _: Value) -> Result<Exchange, RouteFailure> {
        Err(RouteFailure::new(
            "in-process catalog adapter cannot cancel transport requests",
        ))
    }
}

#[async_trait]
impl ToolProviderSubject for Subject {
    fn capabilities(&self) -> BTreeSet<Capability> {
        BTreeSet::from([
            Capability::CallKey,
            Capability::SchemaPin,
            Capability::SystemText,
        ])
    }
    fn plain_stamp(&self) -> RouteStamp {
        RouteStamp {
            principal: "reserved:conformance-runner".into(),
            scope: None,
        }
    }
    fn scoped_principals(&self) -> Option<ScopedPrincipals> {
        None
    }
    fn catalog_arguments(&self) -> Value {
        json!({"preset": self.preset, "params": {"compacting": self.compacting}})
    }
    fn system_text_catalog_arguments(&self) -> Option<Value> {
        Some(
            json!({"preset": self.preset, "params": {"compacting": self.compacting},
            "system_text": {"preset": self.preset, "params": {"compacting": self.compacting}}}),
        )
    }
    fn quick_call(&self) -> CallSpec {
        if self.preset == "worker" || self.preset == "reader" {
            (
                "ctx_search".into(),
                json!({"query": "conformance", "sources": ["note"]}),
            )
        } else {
            ("ctx_note".into(), json!({"action": "read"}))
        }
    }
    fn initial_tool_version_fixture(&self) -> Option<InitialToolVersionFixture> {
        use cortexkit_role_tool_provider::{call::SchemaPin, catalog::ToolVersion};

        // Search is read-only and available in every preset tested here.
        let tool = crate::catalog::definition().tool("ctx_search").unwrap();
        let arguments = json!({"query": "conformance", "sources": ["note"]});
        let mut newer_schema = tool.structure.clone();
        newer_schema["properties"]["scope_hint"] = json!({"type":"string"});
        let mut newer_arguments = arguments.clone();
        newer_arguments["scope_hint"] = json!("current thread");
        let legacy = SchemaPin::new(
            "ctx_search",
            "36ed2de214be00f8a0a281dc7e6bb3da815b9da5c2a233b9c9006f148ee11561",
            1,
        )
        .encode()
        .unwrap();
        Some(InitialToolVersionFixture::new(
            "ctx_search",
            arguments,
            MinorVersionProbe {
                version: ToolVersion::new(1, 1, 0),
                input_schema: newer_schema,
                arguments: newer_arguments,
            },
            Some(legacy),
            "invalid_arguments",
        ))
    }
    fn slow_call(&self) -> Option<CallSpec> {
        None
    }
    /// One probe for each tool the catalog marks read-only. The bound route
    /// names a session with no Setup, so `ctx_expand` answers its tools-only
    /// refusal; the session-level tests cover a compacted session.
    fn fork_calls(&self) -> Vec<CallSpec> {
        vec![
            ("ctx_search".into(), json!({"query": "conformance"})),
            ("ctx_expand".into(), json!({"tag": 1})),
        ]
    }
    /// Every row of every table in the instance's `context.db`: the apps,
    /// the head and every other session read that store, so all of it is
    /// observable. ck-mc never asks the person for approval, so there is no
    /// approval activity to add.
    async fn fork_observable_state(&self, instance: &Instance) -> Result<Value, HarnessError> {
        let error = |e: rusqlite::Error| HarnessError::new(e.to_string());
        let conn = rusqlite::Connection::open_with_flags(
            &instance.db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(error)?;
        let tables: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                  ORDER BY name",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(error)?;
        let mut state = serde_json::Map::new();
        for table in tables {
            let rows: Vec<Value> = conn
                .prepare(&format!("SELECT * FROM \"{table}\""))
                .and_then(|mut statement| {
                    let columns = statement.column_count();
                    statement
                        .query_map([], |row| {
                            (0..columns)
                                .map(|at| {
                                    row.get::<_, rusqlite::types::Value>(at)
                                        .map(|value| json!(format!("{value:?}")))
                                })
                                .collect::<rusqlite::Result<Value>>()
                        })?
                        .collect::<rusqlite::Result<_>>()
                })
                .map_err(error)?;
            state.insert(table, Value::Array(rows));
        }
        Ok(Value::Object(state))
    }
    fn disabled_tool(&self) -> Option<String> {
        None
    }
    fn held_call(&self, _: &Path) -> Option<CallSpec> {
        None
    }
    async fn await_held(&self, _: &str) -> Result<(), HarnessError> {
        Err(HarnessError::new("no held calls"))
    }
    async fn approve(&self, _: &str) -> Result<(), HarnessError> {
        Err(HarnessError::new("no held calls"))
    }
    async fn settle(&self) {}
}

async fn check(preset: &'static str, compacting: bool) {
    let dir = tempfile::tempdir().unwrap();
    let subject = Subject { preset, compacting };
    let catalog_dir = tempfile::tempdir().unwrap();
    let instance = subject.spawn(catalog_dir.path()).await.unwrap();
    let route = subject
        .route(&instance, &subject.plain_stamp())
        .await
        .unwrap();
    let exchange = route
        .request(json!({"name": "tool.catalog", "arguments": subject.catalog_arguments()}))
        .await
        .unwrap();
    let [ObservedFrame::Response(catalog)] = exchange.frames.as_slice() else {
        panic!("catalog refused");
    };
    assert_ne!(catalog["capabilities"]["late_results"], true);
    let report = run_suite(&subject, dir.path()).await.unwrap();
    println!("{preset} compacting={compacting}:\n{}", report.render());
    assert!(
        matches!(
            report.verdict,
            SuiteVerdict::ConformingForDeclaredCapabilities { .. } | SuiteVerdict::Passed
        ),
        "{}",
        report.render()
    );
    let passed = [
        "user_commands_catalog",
        "role_describe_shape",
        "role_describe_cacheable",
        "catalog_schemas_flat",
        "catalog_schemas_portable",
        "catalog_reply_valid",
        "catalog_modes_valid",
        "catalog_emits_events_boolean",
        "catalog_schema_digest_stable",
        "catalog_digest_only",
        "catalog_unknown_preset_refused",
        "catalog_listed_presets_served",
        "catalog_tools_narrowed",
        "catalog_tools_refused",
        "catalog_direct_narrowed",
        "catalog_direct_refused",
        "system_text_digests_match_text",
        "system_text_preflight_digest_stable",
        // Callers omit facts for a provider without system-text-facts/v1;
        // the kit omits them and verifies the real handler's legacy catalog.
        "system_text_facts_legacy_omitted",
        // ck-mc declares no session-notices/v1 and refuses the
        // `notice_templates` member, as the contract asks of a non-declarer.
        "catalog_notice_templates",
        "terminal_frame_on_success",
        "terminal_frame_on_refusal",
        "call_step_accepted",
        "call_key_malformed_refused",
        "call_key_well_formed_accepted",
        "schema_pin_current_accepted",
        "schema_pin_malformed_refused",
        "tool_versions_older_minor_accepted",
        "tool_versions_newer_minor_argument_refused",
        "tool_versions_different_major_refused",
        "tool_versions_malformed_pin_refused",
        "tool_versions_shipped_tp1_admitted",
        // Every preset's catalog marks ctx_search read-only, and the head's
        // and the subagents' also mark ctx_expand.
        "fork_calls_honour_marker",
    ];
    // The catalog adapter cannot produce a held tool call or yield it to a runner.
    let held_release_without_fixture = [
        "held_release_accepted_single_result",
        "held_release_after_restart_yield",
        "held_release_repeat_unknown_call",
        "held_release_settled_first_unknown_call",
        "held_release_runner_restart_unknown_call",
        "held_release_other_scope_unknown_call",
        "held_release_undeclared_route_unknown_call",
        "held_release_withdraw_completed",
    ];
    for case in CASES {
        let outcome = report.outcome(case.name);
        if passed.contains(&case.name) {
            assert_eq!(
                outcome,
                Some(&CaseOutcome::Passed),
                "{}: {}",
                case.name,
                report.render()
            );
        } else if case.name.starts_with("late_results_") {
            assert!(
                matches!(outcome, Some(CaseOutcome::Skipped { missing }) if missing.contains(&Capability::LateResults)),
                "{}: {outcome:?}",
                case.name
            );
        } else if case.name == "session_notices_describe"
            || case.name == "system_text_default_served"
            || case.name.starts_with("stop_session_")
            || case.name.starts_with("call_yield_")
            || held_release_without_fixture.contains(&case.name)
        {
            assert!(
                matches!(outcome, Some(CaseOutcome::Inapplicable { .. })),
                "{}: {outcome:?}",
                case.name
            );
        } else {
            assert!(
                matches!(outcome, Some(CaseOutcome::Skipped { .. })),
                "{}: {outcome:?}",
                case.name
            );
        }
    }
    assert!(report.kills.is_empty());
}

#[tokio::test]
async fn head() {
    check("head", true).await;
}
#[tokio::test]
async fn worker() {
    check("worker", true).await;
}
#[tokio::test]
async fn reader() {
    check("reader", true).await;
}

#[tokio::test]
async fn catalog_selection_does_not_change_tool_call_admission() {
    let dir = tempfile::tempdir().unwrap();
    let subject = Subject {
        preset: "head",
        compacting: true,
    };
    let instance = subject.spawn(dir.path()).await.unwrap();
    let route = subject
        .route(&instance, &subject.plain_stamp())
        .await
        .unwrap();
    let calls = [
        json!({"name": "ctx_search", "arguments": {"query": "conformance", "sources": ["note"]}}),
        json!({"name": "ctx_note", "arguments": {"action": "read"}}),
    ];
    let mut baseline = Vec::new();
    for call in &calls {
        let response = route.request(call.clone()).await.unwrap();
        let [ObservedFrame::Response(reply)] = response.frames.as_slice() else {
            panic!("expected a successful tool reply to {call}");
        };
        assert_ne!(reply["isError"], true, "{reply}");
        assert!(!reply["content"].as_array().unwrap().is_empty());
        baseline.push(reply.clone());
    }

    let catalog = route
        .request(json!({"name": "tool.catalog", "arguments": {"params": {
            "compacting": true, "tools": ["ctx_note", "ctx_search"], "direct": ["ctx_note"],
        }}}))
        .await
        .unwrap();
    let [ObservedFrame::Response(catalog)] = catalog.frames.as_slice() else {
        panic!("expected a narrowed catalog");
    };
    assert_eq!(catalog["tools"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["tools"][0]["name"], "ctx_note");
    // Search is selected but not offered directly to the model. Remove Note
    // from the selection entirely and verify neither call's reply changes.
    let catalog = route
        .request(json!({"name": "tool.catalog", "arguments": {"params": {
            "compacting": true, "tools": ["ctx_search"], "direct": [],
        }}}))
        .await
        .unwrap();
    let [ObservedFrame::Response(catalog)] = catalog.frames.as_slice() else {
        panic!("expected an empty direct catalog");
    };
    assert_eq!(catalog["tools"], json!([]));
    for (call, expected) in calls.into_iter().zip(baseline) {
        let response = route.request(call.clone()).await.unwrap();
        let [ObservedFrame::Response(reply)] = response.frames.as_slice() else {
            panic!("catalog selection unexpectedly blocked {call}");
        };
        assert_eq!(reply, &expected, "{call}");
    }
}
#[tokio::test]
async fn catalog_refuses_unsupported_text_override_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let subject = Subject {
        preset: "head",
        compacting: true,
    };
    let instance = subject.spawn(dir.path()).await.unwrap();
    let route = subject
        .route(&instance, &subject.plain_stamp())
        .await
        .unwrap();
    let mut args = subject.catalog_arguments();
    args["params"]["text_override"] = json!("operator-copy");
    let exchange = route
        .request(json!({"name": "tool.catalog", "arguments": args}))
        .await
        .unwrap();
    let [ObservedFrame::Error(error)] = exchange.frames.as_slice() else {
        panic!("a provider without text overrides must refuse the parameter");
    };
    assert_eq!(error.code, "invalid_request");
    assert_eq!(error.detail, Some(json!({"field": "params.text_override"})));
}

#[tokio::test]
async fn tools_only() {
    check("tools-only", false).await;
    // A frozen composition fixes its tool names, so the kit's preset-changing
    // probes use preflight above. Verify the real non-compacting composition
    // returns exactly the same catalog tools, through the same bound handler.
    let dir = tempfile::tempdir().unwrap();
    let subject = Subject {
        preset: "tools-only",
        compacting: false,
    };
    let instance = subject.spawn(dir.path()).await.unwrap();
    let route = subject
        .route(&instance, &subject.plain_stamp())
        .await
        .unwrap();
    let args = subject.catalog_arguments();
    let preflight = route
        .request(json!({"name":"tool.catalog", "arguments":args}))
        .await
        .unwrap();
    let ObservedFrame::Response(preflight) = &preflight.frames[0] else {
        panic!("catalog refused")
    };
    let mut args = subject.catalog_arguments();
    args["composition"] =
        json!({"providers":[{"provider":crate::MODULE_ID,"tools":preflight["tools"]}]});
    let composed = route
        .request(json!({"name":"tool.catalog", "arguments":args}))
        .await
        .unwrap();
    let ObservedFrame::Response(composed) = &composed.frames[0] else {
        panic!("catalog refused")
    };
    assert_eq!(composed["tools"], preflight["tools"]);
}

#[tokio::test]
async fn oversized_refusal_body_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let subject = Subject {
        preset: "head",
        compacting: true,
    };
    let instance = subject.spawn(dir.path()).await.unwrap();
    let route = subject
        .route(&instance, &subject.plain_stamp())
        .await
        .unwrap();
    let exchange = route
        .request(json!({"name": format!("unknown_{}", "界".repeat(70_000)), "arguments":{}}))
        .await
        .unwrap();
    let ObservedFrame::Error(error) = &exchange.frames[0] else {
        panic!("expected refusal")
    };
    assert_eq!(error.code, "unknown_tool");
    assert!(error.message.contains("bytes omitted here"));
    assert!(error.message.len() <= cortexkit_role_tool_provider::result::MAX_MODEL_VISIBLE_BYTES);
}

#[tokio::test]
async fn one_bind_identity_is_shared_across_roles_and_isolated_by_principal() {
    let dir = tempfile::tempdir().unwrap();
    let subject = Subject {
        preset: "head",
        compacting: true,
    };
    let instance = subject.spawn(dir.path()).await.unwrap();
    for (i, role) in [COMPACTION_ROLE, TOOL_ROLE, HOOK_ROLE]
        .into_iter()
        .enumerate()
    {
        for (j, runner) in ["runner-a", "runner-b"].into_iter().enumerate() {
            let channel = (i * 2 + j + 1) as u16;
            let mut bind = RouteBindRequest::new(
                subc_client_rs::RouteHandle::detached(channel, 1),
                RouteTarget::ToolProvider {
                    module_id: crate::MODULE_ID.into(),
                },
                BindIdentity::new("same-harness", "same-session"),
            );
            bind.principal = Some(Principal::Reserved {
                module_id: runner.into(),
            });
            bind.role_versions = Some(std::collections::BTreeMap::from([(
                role.0.into(),
                role.1.into(),
            )]));
            instance.handler.on_bind(&bind).await;
            assert_eq!(
                instance.handler.bound.lock().unwrap()[&channel]
                    .route
                    .session,
                SessionRef::new(runner, "same-harness", "same-session")
            );
        }
    }
}
