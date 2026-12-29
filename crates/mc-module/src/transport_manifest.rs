//! What this module declares to the daemon at registration: its tools, its
//! services and the capabilities of each.

use cortexkit_role_compaction::COMPACTION_PROVIDES;
use cortexkit_role_step_transform_provider as step;
use serde_json::{json, Value};
use subc_protocol::manifest::{
    CapabilityDeclarations, Concurrency, ConsumerRole, ExecutionMode, IdentityScope,
    LaunchNonceSource, ModuleManifest, OperationDelivery, ProviderRole, Tool,
};

use super::{app_methods, app_move_routes, management_app_methods, provider_declarations};

/// The module's manifest with moves off ([`manifest_for`]).
pub fn manifest(module_id: &str) -> ModuleManifest {
    manifest_for(module_id, false)
}

/// The module's manifest: a tool provider, which is the role runners open
/// their compaction routes to, and its internal services. With
/// `agent_data` on it also declares the `agent-data` service and claims
/// `agent-data/v1`: Entorhinal finds participants in the catalog by the
/// claim, and the daemon opens a route only to a service the module
/// declares, so a participant needs both. With it off, neither is there.
pub fn manifest_for(module_id: &str, agent_data: bool) -> ModuleManifest {
    build_manifest(module_id, agent_data, subc_client_rs::launch_nonce_source)
}

/// Declare the same roles as registration without reading a launch nonce.
pub fn offline_manifest_for(module_id: &str, agent_data: bool) -> ModuleManifest {
    build_manifest(module_id, agent_data, || None)
}

// Automations admits program calls only for tools declared in the manifest.
// Use tool.catalog's full head schemas with smart notes enabled to cover every
// supported argument. Each call is still checked against the chat's own settings.
fn codemode_manifest_tools() -> impl Iterator<Item = Tool> {
    let mut config =
        crate::config::Config::from(crate::pass::Settings::default()).catalog_config(None);
    config.smart_notes_enabled = true;
    let mut catalog = crate::catalog::catalog_answer(
        &json!({"preset": "head", "params": {"tool_descs": "full", "compacting": true}}),
        &config,
    )
    .expect("the bundled head catalog renders");
    let Value::Array(tools) = catalog["tools"].take() else {
        unreachable!("the head catalog returns tools");
    };
    tools.into_iter().filter_map(|mut tool| {
        let name = tool["name"].as_str().expect("catalog tool name");
        if !crate::catalog::serves_codemode(name) {
            return None;
        }
        Some(Tool {
            name: name.to_owned(),
            description: tool["description"].as_str().map(str::to_owned),
            execution_mode: if tool["read_only"].as_bool() == Some(true) {
                ExecutionMode::Pure
            } else {
                ExecutionMode::Mutating
            },
            schema: tool["input_schema"].take(),
        })
    })
}

fn build_manifest(
    module_id: &str,
    agent_data: bool,
    nonce_source: impl FnOnce() -> Option<LaunchNonceSource>,
) -> ModuleManifest {
    let mut provides = vec![
        ProviderRole::ToolProvider {
            tools: std::iter::once(Tool {
                name: "ctx_reduce".into(),
                description: Some(format!(
                    "Drop tagged items you no longer need ({COMPACTION_PROVIDES})."
                )),
                execution_mode: ExecutionMode::Mutating,
                schema: json!({
                    "type": "object",
                    "properties": {"drop": {"type": "string"}},
                    "required": ["drop"],
                }),
            })
            .chain(codemode_manifest_tools())
            .collect(),
            identity_scope: vec![IdentityScope::Session],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        },
        ProviderRole::InternalService {
            service_id: crate::context_read::ROLE.0.into(),
            transport: subc_protocol::manifest::InternalTransport::Bulk,
            agent_facing: false,
            operations: crate::context_read::OPS
                .into_iter()
                .map(str::to_owned)
                .collect(),
        },
        ProviderRole::InternalService {
            service_id: crate::app_read::ROLE.0.into(),
            transport: subc_protocol::manifest::InternalTransport::Bulk,
            agent_facing: false,
            operations: app_methods().map(str::to_owned).collect(),
        },
    ];
    if agent_data {
        provides.push(ProviderRole::InternalService {
            service_id: cortexkit_role_agent_data::SERVICE_ID.into(),
            transport: subc_protocol::manifest::InternalTransport::Bulk,
            agent_facing: false,
            operations: cortexkit_role_agent_data::REQUIRED_OPS
                .iter()
                .map(|op| (*op).to_owned())
                .collect(),
        });
    }
    // Prefrontal checks and moves a chat to another harness through this
    // service; the daemon opens a route only to a service a module declares.
    provides.push(ProviderRole::InternalService {
        service_id: crate::harness_switch::SERVICE_ID.into(),
        transport: subc_protocol::manifest::InternalTransport::Bulk,
        agent_facing: false,
        operations: crate::harness_switch::OPS
            .into_iter()
            .map(str::to_owned)
            .collect(),
    });
    provides.push(ProviderRole::InternalService {
        service_id: crate::import::SERVICE_ID.into(),
        transport: subc_protocol::manifest::InternalTransport::Bulk,
        agent_facing: false,
        operations: crate::import::OPS.into_iter().map(str::to_owned).collect(),
    });
    provides.push(app_move_routes::provider());
    // Entorhinal checks and prefetches every memory pack it installs through
    // this service, once the module claims the memory-pack consumer
    // capability below. Both go together: a claim without the service would
    // make Entorhinal refuse every memory-pack install.
    provides.push(ProviderRole::InternalService {
        service_id: crate::memory_profile::consumer::SERVICE_ID.into(),
        transport: subc_protocol::manifest::InternalTransport::Bulk,
        agent_facing: false,
        operations: crate::memory_profile::consumer::OPS
            .into_iter()
            .map(str::to_owned)
            .collect(),
    });
    // Callosum relays only management operations, so the reads used by
    // remote apps are also declared here as queries. Dispatch still checks
    // the caller's allowlist.
    // Basal's flows read docs proposals over the management surface, so the
    // flow operations are declared there too, as queries. Astrocyte reads
    // the attribution facts there ([`crate::attribution::read`]).
    provides.push(ProviderRole::ManagementSurface {
        operations: management_app_methods()
            .chain(cortexkit_role_user_commands::MODULE_OPS.iter().copied())
            .chain(
                crate::docs_proposals::flow::FLOW_ROUTE_METHODS
                    .iter()
                    .copied(),
            )
            .chain(std::iter::once(crate::attribution::read::METHOD))
            .chain(std::iter::once(cortexkit_restore::run::METHOD_RESTORE_HERE))
            .chain(std::iter::once(crate::module::chat_erase::METHOD))
            .map(|method| subc_protocol::manifest::ManagementOperation {
                name: method.into(),
                kind: if matches!(method, "commands.run" | crate::module::chat_erase::METHOD) {
                    subc_protocol::manifest::ManagementOperationKind::Mutate
                } else {
                    subc_protocol::manifest::ManagementOperationKind::Query
                },
                description: match method {
                    crate::docs_proposals::flow::EVENTS_GET => Some(
                        "Memory lists and documentation proposals addressed to this Fonso".into(),
                    ),
                    crate::docs_proposals::flow::STATE => Some(
                        "Whether a documentation proposal addressed to this Fonso is still pending"
                            .into(),
                    ),
                    crate::diagnostics_findings::OP => Some("Current Magic Context faults".into()),
                    _ => None,
                },
            })
            .collect(),
        config_schema: json!({ "type": "object" }),
        observability: Vec::new(),
        identity_scope: Vec::new(),
        concurrency: Concurrency::ModuleManaged,
    });
    let mut claims = vec![
        subc_protocol::peer::OBSERVED_PEER_CAPABILITY.to_owned(),
        subc_protocol::peer::OPERATOR_APP_CAPABILITY.to_owned(),
        "memory-pack/v1".to_owned(),
        // Entorhinal sends this module every memory-pack install to check
        // and prefetch, and admits its reads of pack bytes, by this claim.
        crate::memory_profile::consumer::CAPABILITY.to_owned(),
        crate::memory_profile::consumer::REPLACES_CAPABILITY.to_owned(),
        crate::memory_profile::consumer::CHANGELOG_CAPABILITY.to_owned(),
        COMPACTION_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_OMITTED_PARTS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_ENTRY_SPEAKS_FOR_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_HOST_PARTS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_HOST_FRAME_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_HOST_FRAMES_PROVIDES.to_owned(),
        // The runner sends its signed floor (reasoning it strips after
        // a tool-set change) only to providers declaring this.
        cortexkit_role_compaction::COMPACTION_SIGNED_FLOOR_PROVIDES.to_owned(),
        // The runner closes messages in place, says how far, and hands a
        // move's list with only the messages in use, to providers declaring
        // this (`Index::note_sealed_through`, `move_in::list`).
        cortexkit_role_compaction::COMPACTION_SEALED_HISTORY_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_HOST_COMPACTED_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_FORKS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_NOTES_TOKENS_PROVIDES.to_owned(),
        // Named readers honor the runner's caps and retry unanswered names.
        // The soft window-budget flag and ride cause are diagnostic only:
        // neither grants rebuild permission nor starts a summary.
        cortexkit_role_compaction::COMPACTION_LIMITS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_MEDIA_LIMITS_PROVIDES.to_owned(),
        cortexkit_role_compaction::COMPACTION_RENDER_FAILED_PROVIDES.to_owned(),
        // The runner serves history whose part numbers it can't establish
        // (entries marked `numbers_unknown`, parts without `tag`) only to
        // providers declaring this. ck-mc keeps such entries as the same
        // messages, answers tag numbers the runner refuses with a tool
        // error, and cuts every view through that history once a summary
        // covers it (see `session::numbers_unknown`).
        cortexkit_role_compaction::COMPACTION_NUMBERS_UNKNOWN_PROVIDES.to_owned(),
        // The runner marks Setup, notices and rides with `statement_epoch`
        // and `statement_seq` only for providers declaring this (allowed from
        // contract 0.3.8 on), so ck-mc can drop a statement from a replaced
        // history and tell a notice that arrived late from newer runner
        // state (see `statement_order`).
        cortexkit_role_compaction::COMPACTION_STATEMENT_SEQ_PROVIDES.to_owned(),
        "mc-app-read/v1".to_owned(),
        "mc-context-read/v1".to_owned(),
        // Prefrontal releases a worker or reader chat only when `chat.erase`
        // accepts those chat classes, so their summaries never outlive the
        // chat. It reads this claim from the daemon catalog instead of
        // probing a mutating operation.
        crate::module::chat_erase::WORKERS_PROVIDES.to_owned(),
        crate::import::OLD_PROJECTS_PROVIDES.to_owned(),
        "doctor/v1".to_owned(),
        cortexkit_role_user_commands::PROVIDES.to_owned(),
        // Core finds tool providers and step-transform providers in
        // the daemon's module catalog by these claims, before it calls
        // `role.describe`. Without them core composes Magic Context
        // into no plan: no tools, no compaction, no `pre_user` hook.
        cortexkit_role_tool_provider::PROVIDES.to_owned(),
        cortexkit_role_tool_provider::STOP_SESSION_V1.to_owned(),
        subc_protocol::call_mode::CALL_MODES_CAPABILITY.to_owned(),
        step::PROVIDES.to_owned(),
        subc_protocol::scope::BIND_NO_PROJECT_CAPABILITY.to_owned(),
        subc_protocol::scope::SCOPE_WORKDIR_CAPABILITY.to_owned(),
        "scope-personal/v1".to_owned(),
        // A flow's route is stamped with its flow, and admitted only to the
        // declared flow operations: ck-mc never
        // treats a call from a flow as a call from the agent that owns it.
        subc_protocol::scope::FLOW_SCOPES_CAPABILITY.to_owned(),
        subc_protocol::scope::SCOPE_ON_BEHALF_OF_CAPABILITY.to_owned(),
        subc_protocol::scope::SCOPE_BILLED_TO_PARENT_CAPABILITY.to_owned(),
    ];
    if agent_data {
        claims.push(cortexkit_role_agent_data::PROVIDES.to_owned());
    }
    let routing = serde_json::to_value(crate::routing::consumer_declarations())
        .expect("routing declarations are JSON");
    let serde_json::Value::Object(routing) = routing else {
        unreachable!("routing declarations serialize as an object")
    };
    // The name `ck setup`, `ck doctor`, `ck health` and the apps show for
    // this module. A rejected name leaves the field out rather than
    // stopping the module, the way a rejected build stamp leaves provenance
    // out below; the setter itself cannot then fail (None always sets).
    let display_name = match subc_protocol::manifest::validate_display_name(
        crate::MODULE_DISPLAY_NAME,
    ) {
        Ok(()) => Some(crate::MODULE_DISPLAY_NAME.to_owned()),
        Err(error) => {
            tracing::warn!(%error, "ck-mc: module display name rejected, sending no display name");
            None
        }
    };
    // Leave confirm_operations unset so the daemon requires the computer's
    // check for every permanent delete, even from a trusted app.
    ModuleManifest::builder(module_id, env!("CARGO_PKG_VERSION"))
        .display_name(display_name)
        .expect("the display name was validated just above")
        // Desktop Settings shows the project's name beneath the descriptive title.
        .module_name(Some("Magic Context".to_owned()))
        .expect("the fixed module name is valid plain text")
        // Lucide icon the apps show beside the module's name in Settings.
        .icon("brain-circuit")
        .expect("the fixed icon name is a valid Lucide name")
        // ck-mc serves through the SDK, which registers over the private
        // channel a daemon hands it at spawn and binds its outbound
        // connections with claims minted on that registration.
        .registration_channel(true)
        .hosts_third_party_code(false)
        .provides(provides)
        .consumes(vec![ConsumerRole::ServiceClient {
            of: vec![crate::spend::MODULE.to_owned()],
        }])
        // Callosum uses this hint to keep the subscription open rather than
        // treating it as a unary query.
        .operation_delivery(std::collections::BTreeMap::from([(
            "context.watch".to_owned(),
            OperationDelivery::WATCH,
        )]))
        .provider_declarations(Some(provider_declarations()))
        // Routing reads the consumers a module owns from its catalog entry,
        // so they stay known while the module is stopped.
        .role_declarations(std::collections::BTreeMap::from([(
            cortexkit_role_routing::ROLE_DECLARATIONS_KEY.to_owned(),
            routing,
        )]))
        // The daemon puts a scope's folder and project on a route's stamp
        // only for a provider that asks; they are where a session's project
        // comes from.
        .capabilities(Some(CapabilityDeclarations {
            provides: claims,
            requires: Vec::new(),
            must_never_reach: Vec::new(),
        }))
        // The events ck-mc publishes on the bus, with the headers a notice
        // carries ([`crate::bus`], [`crate::memory_changed`],
        // [`crate::attribution`]).
        .events(Some(vec![
            crate::docs_proposals::event_declaration(),
            crate::dreamer::tasks::keeper::daily_list::event_declaration(),
            crate::memory_changed::event_declaration(),
            crate::attribution::event_declaration(),
        ]))
        // The build's commit, from MC_BUILD_SHA at compile time. The daemon
        // shows it in module status, and placement checks it to prove the
        // running module is the placed build. A missing or malformed stamp
        // (a plain `cargo build`) leaves it out rather than stopping the
        // module.
        .provenance(
            match subc_protocol::manifest::build_provenance(option_env!("MC_BUILD_SHA"), None, None)
            {
                Ok(provenance) => Some(provenance.with_launch_nonce_source(nonce_source())),
                Err(error) => {
                    tracing::warn!(%error, "ck-mc: MC_BUILD_SHA rejected, build not declared");
                    None
                }
            },
        )
        .build()
}

#[cfg(test)]
#[test]
fn registration_manifest_advertises_personal_scope() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for(crate::MODULE_ID, agent_data)).unwrap();
        let claims = manifest["capabilities"]["provides"].as_array().unwrap();
        assert_eq!(
            claims
                .iter()
                .filter(|claim| claim.as_str() == Some("scope-personal/v1"))
                .count(),
            1
        );
    }
}
