//! `tool.catalog` and `role.describe`: Magic Context's answers under the
//! `tool-provider/v1` role (commons `cortexkit-role-tool-provider`).
//!
//! Pinned request/response fixtures in `src/catalog/fixtures/tool-catalog/`
//! hold the shared catalog bytes; tests compare them independently of metadata
//! the module adds for its own consumers.
//!
//! The tools, their argument schemas and descriptions, and the guidance
//! templates come from `assets/tool_catalog_v1.json`. The fixture generator
//! (`crates/mc-module/gen/gen-tool-catalog.ts`)
//! reads the same files and checks them against the plugin's shipped
//! strings.
//!
//! Smart notes are not part of the module-only version (Basal flows replace
//! them), so the configuration the module serves with always turns them off:
//! `ctx_note` is served without its condition argument and the guidance says
//! nothing about them. The pinned fixtures keep them on, so the shared
//! definition stays checkable against the plugin's own strings.
//!
//! The answer is a pure function of the request (preset, params, composition,
//! system-text item) and the user and project configuration. Session identity,
//! agent and route scope never enter a byte of it, and nothing here reads the
//! store.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use cortexkit_persona::{FactsShape, GuidanceSet, RenderLimits};
use cortexkit_role_compaction::wire::Refusal;
use cortexkit_role_tool_provider::call::ToolMajorPin;
use cortexkit_role_tool_provider::catalog::{
    self, CapabilityGuide, CatalogRequest, SystemTextItem, ToolVersion,
};
use cortexkit_role_tool_provider::{
    errors, ops, CATALOG_DIRECT, CATALOG_TOOLS, CATALOG_TOOLS_OMIT, PROVIDES,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub(crate) const DEFINITION_JSON: &str = include_str!("../assets/tool_catalog_v1.json");
pub(crate) const TOOLS_ONLY_FULL: &str = include_str!("../assets/catalog_tools_only.txt");
pub(crate) const TOOLS_ONLY_LIGHT: &str = include_str!("../assets/catalog_tools_only_light.txt");

/// The `format` the shared definition must declare. A file declaring anything
/// else was written for a different layout, and loading it fails.
const DEFINITION_FORMAT: &str = "magic-context/tool-catalog-definition/1";

/// The `format` member of the value `system_text.preflight_digest` hashes.
const PREFLIGHT_FORMAT: &str = "magic-context/preflight/1";

/// The `provider` value that marks Magic Context's own entry in a composition.
const MODULE_ID: &str = crate::MODULE_ID;

/// The tools the compaction guidance texts name. A session without one of them
/// has no accurate text yet, so a text request for it is refused rather than
/// served a text that names a missing tool.
const TEXT_REQUIRED_TOOLS: [&str; 3] = ["ctx_expand", "ctx_search", "ctx_note"];

/// The structural digest `ctx_reduce`'s schema must keep for all of v1. The
/// Claude Code gateway grants stamping only to a `ctx_reduce` whose name and
/// schema both match, so a different digest would silently turn stamping off
/// there; any change ships together with the gateway change that recognises it.
pub(crate) const FROZEN_CTX_REDUCE_SCHEMA_DIGEST: &str =
    "69c7dd3393dc8af19386eb80f849df7a1943126bfe1a14769bfff1182b88abf6";

/// Keep the same list in unknown-param refusals so existing requests still
/// receive the same diagnostic. The catalog selectors are validated separately.
const LEGACY_TOOL_PARAMS: [&str; 6] = [
    "scope",
    "tool_descs",
    "exclude",
    "behavior",
    "model",
    "compacting",
];
/// The params a system-text item may carry.
const TEXT_PARAMS: [&str; 3] = ["surface", "model", "compacting"];
/// The one param a `dreamer` text item carries: the task's whole system
/// prompt, which the answer serves back unchanged.
pub(crate) const DREAMER_TEXT_PARAM: &str = "text";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CapabilityGuideDefinition {
    pub title: String,
    pub summary: String,
}

/// One tool as the shared definition declares it.
#[derive(Debug, Deserialize)]
pub(crate) struct ToolDefinition {
    pub name: String,
    pub capabilities: Vec<String>,
    /// Display metadata only: the definition deliberately has no agent guide.
    pub capability_guide: CapabilityGuideDefinition,
    pub result_ops: Vec<String>,
    pub semantics: u64,
    /// Served under `scope: read`: the tool writes no project data.
    pub read_scope: bool,
    /// Marked `read_only` in the catalog: a call carrying the role's
    /// `fork_id` (a quick question a runner forks off a head) runs and
    /// changes nothing the person, the head or another session can observe.
    /// Only a tool whose call path honours that may carry the mark; the
    /// transport refuses a fork call to any other tool.
    #[serde(default)]
    pub read_only: bool,
    /// The argument schema without descriptions.
    pub structure: Value,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Definition {
    format: String,
    /// In catalog order.
    pub tools: Vec<ToolDefinition>,
    /// Allowed tools by preset, before config and request filtering.
    preset_tools: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    /// Transitional input spellings, shared with the TypeScript generator.
    preset_aliases: BTreeMap<String, String>,
    /// Descriptions by surface and tool, with separate non-compacting overrides.
    descriptions: Value,
    /// `{full: {tool: {param: text}}, light: ...}`.
    parameter_descriptions: Value,
    /// Guidance templates and the fragments they include, by name.
    texts: BTreeMap<String, String>,
    /// English-plus-endonym names captured from the TypeScript ICU runtime.
    pub language_names: BTreeMap<String, String>,
}

/// The shared definition, parsed once. The files are compiled in, so a
/// malformed one is a build defect the tests catch before it ships.
pub(crate) fn definition() -> &'static Definition {
    static DEFINITION: OnceLock<Definition> = OnceLock::new();
    DEFINITION.get_or_init(|| {
        let mut definition: Definition =
            serde_json::from_str(DEFINITION_JSON).expect("assets/tool_catalog_v1.json parses");
        assert_eq!(
            definition.format, DEFINITION_FORMAT,
            "assets/tool_catalog_v1.json declares another format"
        );
        // The tools-only texts live in their own files so they read as plain
        // text; they join the definition under these names.
        definition
            .texts
            .insert("tools_only/full".to_string(), TOOLS_ONLY_FULL.to_string());
        definition
            .texts
            .insert("tools_only/light".to_string(), TOOLS_ONLY_LIGHT.to_string());
        definition
    })
}

impl Definition {
    pub(crate) fn tool(&self, name: &str) -> Option<&ToolDefinition> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    pub(crate) fn description(&self, surface: Surface, tool: &str) -> Option<&str> {
        self.descriptions
            .get(surface.as_str())
            .and_then(|table| table.get(tool))
            .and_then(Value::as_str)
    }

    fn parameter_description(&self, surface: Surface, tool: &str, param: &str) -> Option<&str> {
        self.parameter_descriptions
            .get(surface.as_str())
            .and_then(|table| table.get(tool))
            .and_then(|table| table.get(param))
            .and_then(Value::as_str)
    }
}

/// Light or full wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Full,
    Light,
}

impl Surface {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "light" => Some(Self::Light),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Light => "light",
        }
    }
}

/// Fleet roles. Compaction is selected separately by the frozen composition,
/// never inferred from a preset name (including a transitional alias).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preset {
    Head,
    Worker,
    Reader,
    Session,
    /// A dreamer task's child session: no tools from Magic Context, and the
    /// system prompt the task rendered from the memory profile, carried in
    /// the item's own params. The child's tools come from other providers.
    Dreamer,
}

impl Preset {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Worker => "worker",
            Self::Reader => "reader",
            Self::Session => "session",
            Self::Dreamer => "dreamer",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        let name = definition()
            .preset_aliases
            .get(value)
            .map_or(value, String::as_str);
        match name {
            "head" => Some(Self::Head),
            "worker" => Some(Self::Worker),
            "reader" => Some(Self::Reader),
            "session" => Some(Self::Session),
            "dreamer" => Some(Self::Dreamer),
            _ => None,
        }
    }

    fn tools(self, compacting: bool) -> &'static [String] {
        // The shared definition has no dreamer role: it lists only what the
        // host plugins serve too.
        if self == Self::Dreamer {
            return &[];
        }
        &definition().preset_tools[if compacting {
            "compacting"
        } else {
            "not_compacting"
        }][self.as_str()]
    }

    pub(crate) fn serves(self, name: &str, compacting: bool) -> bool {
        self.tools(compacting).iter().any(|tool| tool == name)
    }

    pub(crate) fn clean_slate(self) -> bool {
        self == Self::Session
    }
}

/// A preflight has no composition, so its compacting param previews the tools
/// the eventual composition will request. Once a composition exists, its
/// compaction provider remains authoritative and explicit params must agree.
pub(crate) fn compacts_session(arguments: &Value) -> Result<bool, CatalogError> {
    let composition_compacting = if let Some(compaction) = arguments
        .get("composition")
        .and_then(|value| value.get("compaction"))
    {
        let provider = compaction
            .as_object()
            .and_then(|item| item.get("provider"))
            .and_then(Value::as_str)
            .filter(|provider| !provider.is_empty())
            .ok_or_else(|| {
                CatalogError::invalid(
                    "composition.compaction",
                    "compaction must be an object with a non-empty provider",
                )
            })?;
        provider == MODULE_ID
    } else {
        false
    };
    let has_composition = arguments
        .get("composition")
        .and_then(Value::as_object)
        .is_some();
    let parameter_compacting = arguments
        .get("params")
        .and_then(|params| params.get("compacting"))
        .and_then(Value::as_bool);
    let text_parameter_compacting = arguments
        .get("system_text")
        .and_then(|item| item.get("params"))
        .and_then(|params| params.get("compacting"))
        .and_then(Value::as_bool);
    if has_composition
        && [parameter_compacting, text_parameter_compacting]
            .into_iter()
            .flatten()
            .any(|compacting| compacting != composition_compacting)
    {
        return Err(CatalogError::invalid(
            "params.compacting",
            "compacting must agree with composition.compaction.provider",
        ));
    }
    if has_composition {
        Ok(composition_compacting)
    } else {
        Ok(parameter_compacting.unwrap_or(false))
    }
}

/// The configuration a catalog answer depends on, resolved from the user and
/// project tiers. `resolved_json` is the form `preflight_digest` hashes, and
/// matches `config.json` beside the design's examples member for member.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogConfig {
    pub smart_notes_enabled: bool,
    /// Whether a compacting head's catalog declares the `/ctx-status`,
    /// `/ctx-flush` and `/ctx-wrapup` commands. Off until the module serves
    /// `user_command.invoke`, so the catalog never offers a command that
    /// fails.
    pub user_commands: bool,
    pub memory_enabled: bool,
    pub dreamer_runnable: bool,
    pub caveman_text_compression: bool,
    pub language: Option<String>,
    pub surface_default: Surface,
    pub surface_models: BTreeMap<String, Surface>,
    /// The user's own replacement for the primary guidance section, if any.
    pub guidance_override: Option<String>,
    /// User-tier description overrides, by tool name.
    pub tool_descriptions: BTreeMap<String, String>,
    /// Tools the configuration disables by exact name. Magic Context's config
    /// has no such setting yet, so this is empty outside tests.
    pub disabled_tools: Vec<String>,
}

impl CatalogConfig {
    fn resolved_json(&self) -> Value {
        let models: Map<String, Value> = self
            .surface_models
            .iter()
            .map(|(key, surface)| (key.clone(), json!(surface.as_str())))
            .collect();
        let mut resolved = json!({
            // Context management can no longer be switched off, so this is
            // always true. The member stays so the preflight digest keeps
            // the bytes it had for the default configuration.
            "compaction_enabled": true,
            "memory_enabled": self.memory_enabled,
            "dreamer_runnable": self.dreamer_runnable,
            "caveman_text_compression": self.caveman_text_compression,
            "language": self.language,
            "prompt_surface": {"default": self.surface_default.as_str(), "models": models},
            "guidance_override_sha256": self.guidance_override.as_deref().map(sha256_hex),
            "tool_descriptions": self.tool_descriptions,
            "disabled_tools": self.disabled_tools,
        });
        if !self.smart_notes_enabled {
            resolved["smart_notes_enabled"] = json!(false);
        }
        if !self.user_commands {
            resolved["user_commands"] = json!(false);
        }
        resolved
    }

    /// The surface from Magic Context's own config: the request's `model`
    /// param (frozen with the session's plan) looked up in
    /// `prompt_surface.models`, then `prompt_surface.default`.
    fn surface_for_model(&self, model: Option<&str>) -> Surface {
        model
            .into_iter()
            .flat_map(model_key_candidates)
            .find_map(|candidate| self.surface_models.get(&candidate).copied())
            .unwrap_or(self.surface_default)
    }
}

/// Why a catalog request gets no answer.
#[derive(Debug, PartialEq, Eq)]
pub enum CatalogError {
    /// The request is malformed or asks for something Magic Context does not
    /// define: `invalid_request` naming the offending field.
    Invalid { field: String, message: String },
    /// The shipped definition could not produce the answer. A build defect.
    Internal(String),
}

impl CatalogError {
    pub(crate) fn unserved_preset(name: &str) -> Self {
        Self::invalid(
            "preset",
            format!("Magic Context defines no preset {name:?}"),
        )
    }
    fn invalid(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Invalid {
            field: field.into(),
            message: message.into(),
        }
    }

    fn invalid_selector(error: subc_protocol::ErrorBody, param: &str) -> Self {
        let field = errors::invalid_request_field(&error)
            .unwrap_or(param)
            .to_owned();
        Self::invalid(field, error.message)
    }

    /// The refusal the caller gets: the role's `invalid_request` naming the
    /// field, or `internal_error` for a build defect.
    pub(crate) fn into_refusal(self) -> Refusal {
        match self {
            Self::Invalid { field, message } => {
                let body = errors::invalid_request(&field, message);
                Refusal::new(&body.code, body.message, body.detail)
            }
            Self::Internal(message) => Refusal::new("internal_error", message, None),
        }
    }
}

/// The `tool.catalog` answer's bytes (RFC 8785 canonical JSON) for the
/// request `arguments`.
pub fn catalog_answer_bytes(
    arguments: &Value,
    config: &CatalogConfig,
) -> Result<Vec<u8>, CatalogError> {
    let answer = catalog_answer(arguments, config)?;
    jcs_bytes(&answer)
}

/// The `role.describe` answer's bytes. It depends only on the build.
pub fn role_describe_bytes() -> Result<Vec<u8>, CatalogError> {
    let capabilities = vec![
        "compacting-preflight/v1".to_string(),
        cortexkit_role_compaction::COMPACTION_MEDIA_LIMITS_PROVIDES.to_owned(),
        subc_protocol::scope::BIND_NO_PROJECT_CAPABILITY.to_string(),
        subc_protocol::scope::SCOPE_WORKDIR_CAPABILITY.to_string(),
        cortexkit_role_tool_provider::STOP_SESSION_V1.to_owned(),
        CATALOG_TOOLS.to_owned(),
        CATALOG_TOOLS_OMIT.to_owned(),
        CATALOG_DIRECT.to_owned(),
    ];
    jcs_bytes(&json!({
        "majors": [{
            "version": PROVIDES,
            "ops": [ops::ROLE_DESCRIBE, ops::TOOL_CATALOG, ops::TOOL_STOP_SESSION],
            "stability": "alpha",
        }],
        "implementation_version": crate::version_line(),
        "capabilities": capabilities,
        // Core copies `sender` into a session plan's `senders`, which admits
        // ck-mc's reminder sends and the templates they render from. Core
        // admits the sender only when `templates` names every template with
        // its digest and delivery.
        "reminder_templates": {
            "sender": crate::nudges::plan_sender(),
            "templates": crate::nudges::template_catalog(),
        },
    }))
}

pub(crate) fn catalog_answer(
    arguments: &Value,
    config: &CatalogConfig,
) -> Result<Value, CatalogError> {
    catalog_answer_with_tools(arguments, config, None)
}

/// The dreamer preset stays text-only for ordinary children. A lab child's
/// admitted route instead supplies the definitions frozen for that run.
pub(crate) fn lab_answer_bytes(
    arguments: &Value,
    tools: &[Value],
) -> Result<Vec<u8>, CatalogError> {
    let config = crate::config::Config::from(crate::pass::Settings::default()).catalog_config(None);
    let answer = catalog_answer_with_tools(arguments, &config, Some(tools))?;
    jcs_bytes(&answer)
}

fn catalog_answer_with_tools(
    arguments: &Value,
    config: &CatalogConfig,
    lab: Option<&[Value]>,
) -> Result<Value, CatalogError> {
    if !arguments.is_object() {
        return Err(CatalogError::invalid(
            "arguments",
            "tool.catalog arguments must be an object",
        ));
    }
    let request: CatalogRequest = serde_json::from_value(arguments.clone()).map_err(|error| {
        CatalogError::invalid("arguments", format!("tool.catalog arguments: {error}"))
    })?;
    // ck-mc serves no session notices and so doesn't declare
    // session-notices/v1: the contract has a provider like it refuse the
    // `notice_templates` member, even `false`.
    catalog::check_notice_templates_request(&request, &[])
        .map_err(|refusal| CatalogError::invalid("notice_templates", refusal.message))?;
    let preset = request_preset(&request)?;
    // The lab's tool set is fixed, not selected by catalog callers.
    check_tool_params(&request.params, lab.is_none())?;
    if let Some(item) = &request.system_text {
        check_text_params(preset, &item.params)?;
    }
    let compacting = compacts_session(arguments)?;
    let served = served_tools(preset, compacting, &request.params, config);
    if lab.is_some() && preset != Preset::Dreamer {
        return Err(CatalogError::invalid(
            "preset",
            "a lab child uses only the dreamer preset",
        ));
    }
    let available: Vec<&str> = match lab {
        Some(tools) => tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("lab tool name"))
            .collect(),
        None => served.iter().map(|tool| tool.name.as_str()).collect(),
    };
    let has_selection = ["tools", "tools_missing", "direct"]
        .iter()
        .any(|key| request.params.contains_key(*key));
    let selection = has_selection
        .then(|| select_catalog_tools(&request.params, &available))
        .transpose()?;
    let available_names = available.iter().map(|name| (*name).to_owned()).collect();
    let served_names = selection
        .as_ref()
        .map_or(&available_names, |selection| &selection.returned);
    let narrowed = has_selection && served_names.len() < available.len();
    let own = own_tool_names(&request, served_names);
    if request.composition.is_some() && &own != served_names {
        return Err(CatalogError::invalid(
            "composition",
            format!(
                "the composition lists {own:?} under {MODULE_ID}, but this request serves {served_names:?}"
            ),
        ));
    }
    if preset.clean_slate() && compacting && !own.contains("ctx_keep") {
        tracing::warn!(
            "ck-mc: tool.catalog: the session plan omits ctx_keep and cannot free a long chat"
        );
    }
    let composition_digest = request
        .composition
        .as_ref()
        .map(|composition| catalog::composition_digest(&Value::Object(composition.clone())))
        .transpose()
        .map_err(|error| CatalogError::invalid("composition", error.to_string()))?;

    let mut content = Map::new();
    if request.preset.is_none() {
        // Explicit session requests work, but adding the name here would
        // change the digest of the legacy discovery answer. List it when a
        // build changes that catalog anyway.
        content.insert(
            "presets".to_string(),
            json!([
                Preset::Head.as_str(),
                Preset::Worker.as_str(),
                Preset::Reader.as_str(),
                Preset::Dreamer.as_str()
            ]),
        );
    }
    if let Some(digest) = &composition_digest {
        content.insert("composition_digest".to_string(), json!(digest));
    }
    let surface = tool_surface(&request.params, config);
    let mut tools = match lab {
        Some(tools) => tools.to_vec(),
        None => served
            .iter()
            .map(|tool| catalog_tool(tool, surface, compacting, config, preset))
            .collect::<Result<Vec<_>, _>>()?,
    };
    if narrowed {
        tools.retain(|tool| {
            served_names.contains(tool["name"].as_str().expect("catalog tool name"))
        });
    }
    // A narrowed answer may name only capabilities on its returned tools;
    // consumers reject display entries for capabilities the answer omits.
    let guides = capability_guides(&tools);
    if !guides.is_empty() {
        content.insert("capability_guides".into(), json!(guides));
    }
    content.insert("tools".to_string(), Value::Array(tools));
    if config.user_commands && compacting && preset == Preset::Head {
        let declared = catalog::CatalogAnswer::new("", "").with_user_commands(vec![
            cortexkit_role_tool_provider::user_command::UserCommand::new(
                "ctx-status",
                "Show magic context status, pending queue, cache TTL, and debug info",
            ),
            cortexkit_role_tool_provider::user_command::UserCommand::new(
                "ctx-flush",
                "Force-process all pending magic context operations immediately",
            ),
            cortexkit_role_tool_provider::user_command::UserCommand::new(
                "ctx-wrapup",
                "Summarize older history while keeping the newest N messages with optional keep-N",
            ),
        ]);
        content.insert("user_commands".into(), json!(declared.user_commands));
    }
    if let Some(item) = &request.system_text {
        let text_compacting = item
            .params
            .get("compacting")
            .and_then(Value::as_bool)
            .unwrap_or(compacting);
        let text = guidance_text(
            preset,
            text_compacting,
            item,
            &available_names,
            &own,
            selection
                .as_ref()
                .filter(|_| narrowed)
                .map(|selection| &selection.codemode_only),
            config,
        )?;
        let item_digest = sha256_hex(&text);
        let mut system_text = Map::new();
        system_text.insert("item_digest".to_string(), json!(item_digest));
        system_text.insert(
            "preflight_digest".to_string(),
            json!(preflight_digest(
                item,
                config,
                (narrowed || preset.clean_slate()).then_some(&item_digest)
            )?),
        );
        if let Some(digest) = &composition_digest {
            system_text.insert("composition_digest".to_string(), json!(digest));
        }
        system_text.insert("tool_names".to_string(), json!(own));
        system_text.insert("text".to_string(), Value::String(text));
        content.insert("system_text".to_string(), Value::Object(system_text));
    }
    let catalog_digest = sha256_hex_bytes(&jcs_bytes(&Value::Object(content.clone()))?);
    let mut answer = Map::new();
    answer.insert("generation".to_string(), json!(catalog_digest));
    answer.insert("catalog_digest".to_string(), json!(catalog_digest));
    if request.digest_only != Some(true) {
        answer.extend(content);
    }
    // Outside the digest, which covers only what is served.
    if let Some(omitted) = selection.and_then(|selection| selection.omitted) {
        answer.insert("omitted".to_string(), json!(omitted));
    }
    Ok(Value::Object(answer))
}

fn capability_guides(tools: &[Value]) -> BTreeMap<String, CapabilityGuide> {
    let tags: BTreeSet<_> = tools
        .iter()
        .filter_map(|tool| tool["capabilities"].as_array())
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut guides = BTreeMap::new();
    for tool in &definition().tools {
        for tag in &tool.capabilities {
            if tags.contains(tag.as_str()) {
                guides.insert(
                    tag.clone(),
                    CapabilityGuide::titled(
                        tool.capability_guide.title.as_str(),
                        tool.capability_guide.summary.as_str(),
                    ),
                );
            }
        }
    }
    guides
}

fn request_preset(request: &CatalogRequest) -> Result<Preset, CatalogError> {
    let text_preset = match &request.system_text {
        Some(item) => {
            let text_name = item.preset.as_deref().unwrap_or("head");
            Some(Preset::parse(text_name).ok_or_else(|| CatalogError::unserved_preset(text_name))?)
        }
        None => None,
    };
    // A dreamer child's plan names Magic Context only as a text item, so a
    // runner may fetch it with no tool preset of its own.
    if text_preset == Some(Preset::Dreamer) && request.preset.is_none() {
        return Ok(Preset::Dreamer);
    }
    let name = request.preset.as_deref().unwrap_or("head");
    let preset = Preset::parse(name).ok_or_else(|| CatalogError::unserved_preset(name))?;
    if let (Some(item), Some(text_preset)) = (&request.system_text, text_preset) {
        let text_name = item.preset.as_deref().unwrap_or("head");
        if text_preset != preset {
            return Err(CatalogError::invalid(
                "system_text.preset",
                format!(
                    "the text item's preset {:?} must be the tool item's {name:?}",
                    text_name
                ),
            ));
        }
    }
    Ok(preset)
}

fn check_tool_params(
    params: &Map<String, Value>,
    accepts_selectors: bool,
) -> Result<(), CatalogError> {
    for (key, value) in params {
        let field = format!("params.{key}");
        let valid = match key.as_str() {
            "scope" => one_of(value, &["read", "readwrite", "all"]),
            "tool_descs" => one_of(value, &["concise", "full"]),
            "behavior" => one_of(value, &["autonomous", "interactive"]),
            "model" => value.is_string(),
            "compacting" => value.is_boolean(),
            "tools" | "tools_missing" | "direct" if accepts_selectors => continue,
            "exclude" => value.as_array().is_some_and(|names| {
                names.iter().all(|name| {
                    name.as_str()
                        .is_some_and(|name| definition().tool(name).is_some())
                })
            }),
            _ => {
                return Err(CatalogError::invalid(
                    field,
                    format!("unknown param {key:?}; Magic Context accepts {LEGACY_TOOL_PARAMS:?}"),
                ))
            }
        };
        if !valid {
            return Err(CatalogError::invalid(
                field,
                format!("unsupported value {value} for param {key:?}"),
            ));
        }
    }
    Ok(())
}

type ToolNames = BTreeSet<String>;

struct CatalogSelection {
    /// The tools the answer lists.
    returned: ToolNames,
    /// Selected tools that only a program can call.
    codemode_only: ToolNames,
    /// Requested names that aren't served, when the request asked to leave
    /// them out.
    omitted: Option<Vec<String>>,
}

fn select_catalog_tools(
    params: &Map<String, Value>,
    served: &[&str],
) -> Result<CatalogSelection, CatalogError> {
    // The crate's selectors need names only. Keep the original entries and
    // order when projecting the selection back onto the wire catalog.
    let entries: Vec<_> = served
        .iter()
        .map(|name| catalog::CatalogTool::new(*name, "", 0, Value::Null))
        .collect();
    let shape = catalog::check_tools_param(params);
    let invalid_tools = |error| CatalogError::invalid_selector(error, "params.tools");
    let invalid_direct = |error| CatalogError::invalid_selector(error, "params.direct");
    // The selection checks shape and availability together, to report an
    // unserved name before a later malformed element.
    let selection = catalog::select_tools_omitting(params, &entries).map_err(invalid_tools)?;
    let selected = selection.tools;
    shape.map_err(invalid_tools)?;
    catalog::check_direct_param(params).map_err(invalid_direct)?;
    let direct = catalog::select_direct(params, &selected).map_err(invalid_direct)?;
    let returned: ToolNames = direct.iter().map(|tool| tool.name.clone()).collect();
    let codemode_only = selected
        .iter()
        .filter(|tool| !returned.contains(&tool.name))
        .map(|tool| tool.name.clone())
        .collect();
    Ok(CatalogSelection {
        returned,
        codemode_only,
        omitted: selection.omitted,
    })
}

fn check_text_params(preset: Preset, params: &Map<String, Value>) -> Result<(), CatalogError> {
    if preset == Preset::Dreamer {
        let field = format!("system_text.params.{DREAMER_TEXT_PARAM}");
        let valid = params.len() == 1
            && params
                .get(DREAMER_TEXT_PARAM)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty());
        if !valid {
            return Err(CatalogError::invalid(
                field,
                "a dreamer text item carries exactly one non-empty text",
            ));
        }
        return Ok(());
    }
    for (key, value) in params {
        let field = format!("system_text.params.{key}");
        let valid = match key.as_str() {
            "surface" => one_of(value, &["light", "full"]),
            "model" => value.is_string(),
            "compacting" => value.is_boolean(),
            _ => {
                return Err(CatalogError::invalid(
                    field,
                    format!("unknown text param {key:?}; Magic Context accepts {TEXT_PARAMS:?}"),
                ))
            }
        };
        if !valid {
            return Err(CatalogError::invalid(
                field,
                format!("unsupported value {value} for text param {key:?}"),
            ));
        }
    }
    Ok(())
}

fn one_of(value: &Value, allowed: &[&str]) -> bool {
    value.as_str().is_some_and(|value| allowed.contains(&value))
}

pub(crate) fn served_tools(
    preset: Preset,
    compacting: bool,
    params: &Map<String, Value>,
    config: &CatalogConfig,
) -> Vec<&'static ToolDefinition> {
    let excluded: BTreeSet<&str> = params
        .get("exclude")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let read_only = params.get("scope").and_then(Value::as_str) == Some("read");
    definition()
        .tools
        .iter()
        .filter(|tool| {
            let name = tool.name.as_str();
            preset.serves(name, compacting)
                && !(name == "ctx_memory" && !config.memory_enabled)
                && !config
                    .disabled_tools
                    .iter()
                    .any(|disabled| disabled == name)
                && !excluded.contains(name)
                && !(read_only && !tool.read_scope)
        })
        .collect()
}

/// Magic Context's own tool names as the request's composition lists them. A
/// preflight request carries no composition, so the served names stand in.
fn own_tool_names(request: &CatalogRequest, served: &BTreeSet<String>) -> BTreeSet<String> {
    let Some(composition) = &request.composition else {
        return served.clone();
    };
    composition
        .get("providers")
        .and_then(Value::as_array)
        .and_then(|providers| {
            providers
                .iter()
                .find(|entry| entry.get("provider").and_then(Value::as_str) == Some(MODULE_ID))
        })
        .and_then(|entry| entry.get("tools"))
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn tool_surface(params: &Map<String, Value>, config: &CatalogConfig) -> Surface {
    match params.get("tool_descs").and_then(Value::as_str) {
        Some("concise") => Surface::Light,
        Some("full") => Surface::Full,
        _ => config.surface_for_model(params.get("model").and_then(Value::as_str)),
    }
}

fn text_surface(params: &Map<String, Value>, config: &CatalogConfig) -> Surface {
    params
        .get("surface")
        .and_then(Value::as_str)
        .and_then(Surface::parse)
        .unwrap_or_else(|| config.surface_for_model(params.get("model").and_then(Value::as_str)))
}

/// The tool's argument schema at `surface`: its structure with each property's
/// description added.
pub(crate) fn input_schema(tool: &ToolDefinition, surface: Surface) -> Result<Value, CatalogError> {
    let mut schema = tool.structure.clone();
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return Err(CatalogError::Internal(format!(
            "{}'s structure has no properties",
            tool.name
        )));
    };
    for (param, property) in properties.iter_mut() {
        let text = definition()
            .parameter_description(surface, &tool.name, param)
            .ok_or_else(|| {
                CatalogError::Internal(format!(
                    "no {} description for {}.{param}",
                    surface.as_str(),
                    tool.name
                ))
            })?;
        let Some(property) = property.as_object_mut() else {
            return Err(CatalogError::Internal(format!(
                "{}.{param} is not a schema object",
                tool.name
            )));
        };
        property.insert("description".to_string(), json!(text));
    }
    Ok(schema)
}

/// Why a call's schema pin can't be honoured: the published refusal code and
/// its `{tool, expected, current}` detail.
pub(crate) struct PinRefusal {
    pub code: &'static str,
    pub detail: Value,
}

/// Schemas a tool had before this build changed it, which this build still
/// honours: each is a narrower form of the current schema (it lacks optional
/// properties, or limits a string to a fixed list), so every call in the
/// earlier shape is a valid call now and means what it meant then.
/// A session keeps the tool schema it was started with until its host
/// restarts it, so without these a schema change would refuse every call
/// such a session makes. These digests still admit calls with legacy (`tp1`)
/// pins: each honoured earlier or current legacy pin maps to version 1.0.0.
///
/// - `ctx_memory` before 0.50: without the optional `level` (a write without
///   a level goes to the project, as every write did then), and with
///   `category` limited to the coding profile's five tags.
/// - `ctx_memory` with `level` and that same fixed `category` list. The list
///   left the schema when categories began to come from the session's memory
///   profile; those five tags are still what a coding session writes under.
/// - `ctx_memory` before the keeper added `restore` to the action enum.
/// - `ctx_memory` with `restore` but without `accept` and `keep`.
/// - `ctx_memory` before the read-only `list` action and its optional
///   `offset`; a call in that shape never names either.
/// - `ctx_expand` before the optional `offset`; a call without it reads from
///   the start of the item, exactly as before.
const HONOURED_EARLIER: &[(&str, &str)] = &[
    (
        "ctx_memory",
        "5bc58e0a428284bf88fe3db03a3ce56a1d33ce45d2171e1e45eef4bccd2ccfd3",
    ),
    (
        "ctx_memory",
        "de59b47f087c33bb84d20fe9eec0f5cdd5692089aa43e4bf19b72dcb53292cbc",
    ),
    (
        "ctx_memory",
        "b3e2c4e45e8b1a30900ca47d892206945655b2f131c6977cbfe4cedb5b9d1e15",
    ),
    (
        "ctx_memory",
        "77a200eeb4cac7125e44be6d1e34e62f91c3ebc344ec5c60f51419c15bad6dfd",
    ),
    (
        "ctx_memory",
        "bef9f90f57a07e9e37d958c7c234c77da4a06008e5c47425eef987c12763012a",
    ),
    (
        "ctx_expand",
        "f54234afb812c68a51ecf0e16d282c2c559c3170e689b9c19b3a07a9fde7cac0",
    ),
];

// Every shipped legacy pin predates explicit versions and belongs to major 1.
pub(crate) const LEGACY_TOOL_VERSION: ToolVersion = ToolVersion::new(1, 0, 0);

// Raise the middle number for changed descriptions or optional arguments.
// Raise the last for a correction that changes no meaning or model-visible
// text. Raise the first only for a change in meaning, after checking with the
// owner: running chats pinned to the previous major will be refused.
// Keep the shared asset version-free: other repositories pin its bytes.
const TOOL_VERSIONS: &[(&str, ToolVersion)] = &[
    ("ctx_reduce", ToolVersion::new(1, 0, 0)),
    ("ctx_expand", ToolVersion::new(1, 0, 0)),
    ("ctx_note", ToolVersion::new(1, 0, 0)),
    ("ctx_memory", ToolVersion::new(1, 0, 0)),
    ("ctx_search", ToolVersion::new(1, 0, 0)),
    ("ctx_keep", ToolVersion::new(1, 0, 0)),
];

impl ToolDefinition {
    pub(crate) fn version(&self) -> ToolVersion {
        TOOL_VERSIONS
            .iter()
            .find_map(|(name, version)| (*name == self.name).then_some(*version))
            .unwrap_or_else(|| panic!("{} has no tool version", self.name))
    }
}

pub(crate) fn current_major_pin(
    tool: &ToolDefinition,
    config: &CatalogConfig,
) -> Result<String, CatalogError> {
    // Surface and preset change wording only. The structural variant comes
    // from the route's project configuration, not from the rejected pin.
    let schema = schema_variant(tool, config.surface_default, config.smart_notes_enabled)?;
    let digest = catalog::schema_digest(&schema)
        .map_err(|error| CatalogError::Internal(error.to_string()))?;
    ToolMajorPin::new(&tool.name, digest, tool.version().major)
        .encode()
        .map_err(|error| CatalogError::Internal(error.to_string()))
}

pub(crate) fn unknown_major_argument(tool: &ToolDefinition, arguments: &Value) -> Option<String> {
    // The full structure includes even the smart-note fields. The variants
    // and earlier schemas only narrow it, and null extras carry no intent.
    let properties = tool.structure["properties"].as_object()?;
    let (unknown, _) = arguments
        .as_object()?
        .iter()
        .find(|(name, value)| !value.is_null() && !properties.contains_key(*name))?;
    let allowed = properties.keys().map(String::as_str).collect::<Vec<_>>();
    Some(format!(
        "{} does not take {unknown:?}; its arguments are {}.",
        tool.name,
        allowed.join(", ")
    ))
}

/// The schema digests this build renders for `tool`: on either surface, and
/// for `ctx_note` with or without the smart-note fields.
fn current_digests(tool: &ToolDefinition) -> Vec<String> {
    let mut current = Vec::new();
    for surface in [Surface::Full, Surface::Light] {
        let Ok(schema) = input_schema(tool, surface) else {
            continue;
        };
        let mut variants = vec![schema.clone()];
        if tool.name == "ctx_note" {
            let mut without = schema;
            disable_smart_note_schema(&mut without);
            variants.push(without);
        }
        for digest in variants
            .iter()
            .filter_map(|schema| catalog::schema_digest(schema).ok())
        {
            if !current.contains(&digest) {
                current.push(digest);
            }
        }
    }
    current
}

/// Every legacy pin this build honours, one line each: `<tool> <semantics>
/// <digest> current` for a schema it renders, `... earlier` for one in
/// [`HONOURED_EARLIER`]. `<tool> major <major> current` records the major
/// advertised for versioned (`tp2`) pins. The placement script checks what
/// the deployed build serves against what the staged build admits: a running
/// session may still call a tool with its frozen pin after placement.
pub fn pin_report() -> Vec<String> {
    let mut lines = Vec::new();
    for tool in &definition().tools {
        let major = tool.version().major;
        lines.push(format!("{} major {major} current", tool.name));
        if major != LEGACY_TOOL_VERSION.major {
            continue;
        }
        for digest in current_digests(tool) {
            lines.push(format!("{} {} {digest} current", tool.name, tool.semantics));
        }
        for (_, digest) in HONOURED_EARLIER
            .iter()
            .filter(|(name, _)| *name == tool.name)
        {
            lines.push(format!("{} {} {digest} earlier", tool.name, tool.semantics));
        }
    }
    lines
}

/// Check a call's parsed schema pin against what ck-mc serves now. A pinned
/// schema is honoured when it is one this build renders for the tool, on
/// either surface and with or without the smart-note fields: every variant
/// takes the same arguments, so a session that froze any of them can still
/// call the tool. It is also honoured when it is one of the earlier schemas
/// in [`HONOURED_EARLIER`]. The semantics must be the tool's current version.
pub(crate) fn check_pin(
    pin: &cortexkit_role_tool_provider::call::SchemaPin,
) -> Result<(), PinRefusal> {
    let Some(tool) = definition().tool(&pin.tool) else {
        // An unknown tool is refused by name elsewhere.
        return Ok(());
    };
    let current = current_digests(tool);
    let earlier = HONOURED_EARLIER
        .iter()
        .any(|(name, digest)| *name == tool.name && *digest == pin.schema_digest);
    if !earlier && !current.contains(&pin.schema_digest) {
        return Err(PinRefusal {
            code: cortexkit_role_tool_provider::errors::TOOL_SCHEMA_CHANGED,
            detail: json!({
                "tool": tool.name,
                "expected": pin.schema_digest,
                "current": current.first(),
            }),
        });
    }
    if pin.semantics != tool.semantics {
        return Err(PinRefusal {
            code: cortexkit_role_tool_provider::errors::TOOL_SEMANTICS_CHANGED,
            detail: json!({
                "tool": tool.name,
                "expected": pin.semantics,
                "current": tool.semantics,
            }),
        });
    }
    Ok(())
}

#[cfg(test)]
mod pin_tests {
    use super::*;
    use cortexkit_role_tool_provider::call::SchemaPin;

    fn current(name: &str, surface: Surface, smart_notes: bool) -> String {
        let tool = definition().tool(name).unwrap();
        let mut schema = input_schema(tool, surface).unwrap();
        if !smart_notes {
            disable_smart_note_schema(&mut schema);
        }
        catalog::schema_digest(&schema).unwrap()
    }

    #[test]
    fn every_schema_variant_this_build_serves_is_honoured() {
        let semantics = definition().tool("ctx_note").unwrap().semantics;
        for (surface, smart_notes) in [
            (Surface::Full, true),
            (Surface::Light, true),
            (Surface::Full, false),
        ] {
            let pin = SchemaPin::new(
                "ctx_note",
                current("ctx_note", surface, smart_notes),
                semantics,
            );
            assert!(check_pin(&pin).is_ok());
        }
    }

    /// Each earlier schema must be a narrower form of the current one, or a
    /// call in its shape could mean something else now. Earlier `ctx_memory`
    /// schemas lacked some keeper actions, or the `list` action and its
    /// `offset`; two also limit `category` to coding tags,
    /// and the oldest lacks the optional `level`. The earlier `ctx_expand`
    /// schema lacks the optional `offset`.
    #[test]
    fn an_earlier_schema_is_a_narrower_form_of_the_current_one() {
        let tool = definition().tool("ctx_memory").unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for surface in [Surface::Full, Surface::Light] {
            let mut schema = input_schema(tool, surface).unwrap();
            let required = schema["required"].as_array().cloned().unwrap_or_default();
            assert!(!required.contains(&json!("level")), "level stays optional");
            assert!(
                !required.contains(&json!("offset")),
                "offset stays optional"
            );
            assert!(schema["properties"]
                .as_object_mut()
                .unwrap()
                .remove("offset")
                .is_some());
            for removed in [&["list"][..], &["accept", "keep"][..], &["restore"][..]] {
                let actions = schema["properties"]["action"]["enum"]
                    .as_array_mut()
                    .unwrap();
                assert!(removed
                    .iter()
                    .all(|action| actions.contains(&json!(action))));
                actions.retain(|action| {
                    !action
                        .as_str()
                        .is_some_and(|action| removed.contains(&action))
                });
                let digest = catalog::schema_digest(&schema).unwrap();
                assert!(HONOURED_EARLIER.contains(&("ctx_memory", digest.as_str())));
                seen.insert(digest);
            }
            let category = &mut schema["properties"]["category"];
            assert_eq!(category["type"], "string");
            assert!(category.get("enum").is_none(), "any tag is a valid string");
            category["enum"] = json!([
                "PROJECT_RULES",
                "ARCHITECTURE",
                "CONSTRAINTS",
                "CONFIG_VALUES",
                "NAMING"
            ]);
            for without_level in [false, true] {
                if without_level {
                    schema["properties"]
                        .as_object_mut()
                        .unwrap()
                        .remove("level");
                }
                let digest = catalog::schema_digest(&schema).unwrap();
                assert!(
                    HONOURED_EARLIER.contains(&("ctx_memory", digest.as_str())),
                    "{surface:?} without_level={without_level}: {digest}"
                );
                seen.insert(digest);
            }
        }
        // Earlier `ctx_expand` schemas lacked the optional `offset`.
        let expand = definition().tool("ctx_expand").unwrap();
        for surface in [Surface::Full, Surface::Light] {
            let Ok(mut schema) = input_schema(expand, surface) else {
                continue;
            };
            let required = schema["required"].as_array().cloned().unwrap_or_default();
            assert!(
                !required.contains(&json!("offset")),
                "offset stays optional"
            );
            assert!(schema["properties"]
                .as_object_mut()
                .unwrap()
                .remove("offset")
                .is_some());
            let digest = catalog::schema_digest(&schema).unwrap();
            assert!(
                HONOURED_EARLIER.contains(&("ctx_expand", digest.as_str())),
                "{surface:?}: {digest}"
            );
            seen.insert(digest);
        }
        // Nothing is honoured that this test did not derive.
        assert_eq!(seen.len(), HONOURED_EARLIER.len());
    }

    /// The placement script compares these lines between builds, so every
    /// pin `check_pin` honours must be in them, and nothing else.
    #[test]
    fn the_pin_report_lists_exactly_the_pins_this_build_honours() {
        let report = pin_report();
        assert!(!report.is_empty());
        for line in &report {
            let fields: Vec<&str> = line.split(' ').collect();
            assert_eq!(fields.len(), 4, "{line}");
            if fields[1] == "major" {
                assert!(definition().tool(fields[0]).is_some(), "{line}");
                assert_eq!(&fields[2..], &["1", "current"], "{line}");
                continue;
            }
            assert!(matches!(fields[3], "current" | "earlier"), "{line}");
            let pin = SchemaPin::new(fields[0], fields[2].to_owned(), fields[1].parse().unwrap());
            assert!(check_pin(&pin).is_ok(), "{line}");
        }
        for tool in &definition().tools {
            assert!(report.contains(&format!("{} major 1 current", tool.name)));
            for digest in current_digests(tool) {
                assert!(report.contains(&format!(
                    "{} {} {digest} current",
                    tool.name, tool.semantics
                )));
            }
        }
        for (name, digest) in HONOURED_EARLIER {
            let semantics = definition().tool(name).unwrap().semantics;
            assert!(
                report.contains(&format!("{name} {semantics} {digest} earlier")),
                "{name} {digest}"
            );
        }
    }

    #[test]
    fn a_session_pinned_to_ctx_memory_before_0_50_can_still_call_it() {
        let tool = definition().tool("ctx_memory").unwrap();
        let pin = SchemaPin::new(
            "ctx_memory",
            "de59b47f087c33bb84d20fe9eec0f5cdd5692089aa43e4bf19b72dcb53292cbc".to_owned(),
            tool.semantics,
        );
        assert!(check_pin(&pin).is_ok());
        // An earlier schema of one tool is no pin for another.
        let note = definition().tool("ctx_note").unwrap();
        let elsewhere = SchemaPin::new(
            "ctx_note",
            "de59b47f087c33bb84d20fe9eec0f5cdd5692089aa43e4bf19b72dcb53292cbc".to_owned(),
            note.semantics,
        );
        assert!(check_pin(&elsewhere).is_err());
    }

    #[test]
    fn a_pin_this_build_cannot_serve_is_refused_by_name() {
        let tool = definition().tool("ctx_note").unwrap();
        let stale = SchemaPin::new("ctx_note", "0".repeat(64), tool.semantics);
        let refused = check_pin(&stale).err().unwrap();
        assert_eq!(refused.code, "tool_schema_changed");
        assert_eq!(refused.detail["tool"], "ctx_note");
        let newer = SchemaPin::new(
            "ctx_note",
            current("ctx_note", Surface::Full, true),
            tool.semantics + 1,
        );
        assert_eq!(
            check_pin(&newer).err().unwrap().code,
            "tool_semantics_changed"
        );
    }
}

pub(crate) fn serves_codemode(name: &str) -> bool {
    matches!(
        name,
        "ctx_expand" | "ctx_search" | "ctx_memory" | "ctx_note"
    )
}

fn schema_variant(
    tool: &ToolDefinition,
    surface: Surface,
    smart_notes: bool,
) -> Result<Value, CatalogError> {
    let mut schema = input_schema(tool, surface)?;
    if tool.name == "ctx_note" && !smart_notes {
        disable_smart_note_schema(&mut schema);
    }
    Ok(schema)
}

fn catalog_tool(
    tool: &ToolDefinition,
    surface: Surface,
    compacting: bool,
    config: &CatalogConfig,
    preset: Preset,
) -> Result<Value, CatalogError> {
    let mut schema = schema_variant(tool, surface, config.smart_notes_enabled)?;
    let schema_digest = catalog::schema_digest(&schema)
        .map_err(|error| CatalogError::Internal(error.to_string()))?;
    if tool.name == "ctx_reduce" && schema_digest != FROZEN_CTX_REDUCE_SCHEMA_DIGEST {
        return Err(CatalogError::Internal(format!(
            "ctx_reduce's schema digest is {schema_digest}, but it is frozen for v1 at \
             {FROZEN_CTX_REDUCE_SCHEMA_DIGEST}; change it only together with the gateway"
        )));
    }
    let custom_description = config.tool_descriptions.get(&tool.name);
    // The shared descriptions assume access to the project archive and
    // other compaction tools. A quick chat may have neither.
    let session_description = if preset.clean_slate() {
        match tool.name.as_str() {
            "ctx_reduce" => Some("Stamp tags you no longer need. The items stay readable until Magic Context applies the queued drops. Look at each tag; never blanket-stamp a range. Give individual tags and ranges, for example \"1,4-6\"."),
            "ctx_expand" => {
                schema["properties"]["start"]["description"] =
                    json!("First whole-message ordinal of the range, not a tag number.");
                schema["properties"]["message"]["description"] =
                    json!("One whole-message ordinal, not a tag number. Use alone.");
                Some("Recover original content from this chat. Use tag=N for one tagged item (including a dropped placeholder), message=N for a whole message, or start/end for a range of whole-message ordinals. With a range, verbose=true shows message and part previews. A tag and a message ordinal are different numbers.")
            }
            _ => None,
        }
    } else {
        None
    };
    let description = match session_description.or(custom_description.map(String::as_str)) {
        Some(text) => text,
        None => (!compacting)
            .then(|| {
                definition()
                    .descriptions
                    .get("not_compacting")?
                    .get(surface.as_str())?
                    .get(&tool.name)?
                    .as_str()
            })
            .flatten()
            .or_else(|| definition().description(surface, &tool.name))
            .ok_or_else(|| {
                CatalogError::Internal(format!(
                    "no {} description for {}",
                    surface.as_str(),
                    tool.name
                ))
            })?,
    };
    let description =
        if tool.name == "ctx_note" && !config.smart_notes_enabled && custom_description.is_none() {
            without_smart_note_description(
                definition()
                    .description(surface, &tool.name)
                    .unwrap_or(description),
            )
        } else {
            description.to_string()
        };
    let mut entry = json!({
        "name": tool.name,
        "schema_digest": schema_digest,
        "semantics": tool.semantics,
        "version": tool.version(),
        "result_ops": tool.result_ops,
        "capabilities": tool.capabilities,
        "description": description,
        "input_schema": schema,
    });
    if serves_codemode(&tool.name) {
        use cortexkit_role_tool_provider::CallMode;
        entry["modes"] = json!([CallMode::Classic, CallMode::Codemode]);
    }
    // The role sends the mark only as `true`; an unmarked tool omits it.
    if tool.read_only {
        entry["read_only"] = Value::Bool(true);
    }
    Ok(entry)
}

fn guidance_text(
    preset: Preset,
    compacting: bool,
    item: &SystemTextItem,
    available: &ToolNames,
    own: &ToolNames,
    codemode_only: Option<&ToolNames>,
    config: &CatalogConfig,
) -> Result<String, CatalogError> {
    if preset == Preset::Dreamer {
        // Checked by `check_text_params`: the task's prompt, served as sent.
        return Ok(item.params[DREAMER_TEXT_PARAM]
            .as_str()
            .unwrap_or_default()
            .to_owned());
    }
    if !compacting && preset != Preset::Head {
        return Ok(String::new());
    }
    if preset.clean_slate() {
        return Ok(session_guidance(own));
    }
    // Check the available set first so selection cannot rescue a request that
    // already fails. Only recheck what the text teaches after narrowing: with
    // exclude alone the existing text can name an excluded tool.
    let required: &[&str] = if !compacting {
        &["ctx_search", "ctx_note"]
    } else if preset != Preset::Head {
        &["ctx_expand", "ctx_search"]
    } else {
        &TEXT_REQUIRED_TOOLS
    };
    check_guidance_tools(required.iter().copied(), available, None)?;
    let surface = text_surface(&item.params, config).as_str();
    let directive = primary_language_directive(config.language.as_deref());
    let flags = TextFlags {
        memory: config.memory_enabled && own.contains("ctx_memory"),
        dreamer: config.dreamer_runnable && config.smart_notes_enabled,
        caveman: config.caveman_text_compression,
        language: !directive.is_empty(),
    };
    let mut values = BTreeMap::new();
    values.insert("language_directive", directive);
    let reduce = own.contains("ctx_reduce");
    let name = if let (Preset::Head, Some(text)) = (preset, &config.guidance_override) {
        // A user's override replaces the primary section, not the runtime
        // clauses (markings, caveman, language).
        values.insert(
            "override",
            if config.smart_notes_enabled {
                text.clone()
            } else {
                without_smart_note_guidance(text)
            },
        );
        "override".to_string()
    } else {
        let variant = match preset {
            // Subagent guidance teaches how to use message tags to queue work
            // for removal with ctx_reduce. Without that tool, don't teach it.
            Preset::Worker | Preset::Reader if !reduce => return Ok(String::new()),
            Preset::Worker | Preset::Reader => ShippedGuidance::Worker,
            Preset::Head if !compacting => ShippedGuidance::ToolsOnly,
            Preset::Head if reduce => ShippedGuidance::HeadReduce,
            Preset::Head => ShippedGuidance::HeadNoReduce,
            Preset::Dreamer | Preset::Session => unreachable!("handled above"),
        };
        if codemode_only.is_some() {
            check_guidance_tools(variant.teaches(&flags), own, codemode_only)?;
        }
        variant.template(surface)
    };
    render_text(&name, &flags, &values).map_err(CatalogError::Internal)
}

fn session_guidance(own: &ToolNames) -> String {
    [
        ("ctx_keep", "When a Magic Context reminder asks, call `ctx_keep` with the tags you still need, most important first, and a short note on where the chat stands."),
        ("ctx_reduce", "Use `ctx_reduce` to mark individual tagged items you no longer need. Stamping queues them for removal from context; it does not delete them."),
        ("ctx_expand", "Use `ctx_expand` to recover an original item from this chat by its tag."),
    ]
    .into_iter()
    .filter_map(|(name, instruction)| own.contains(name).then_some(instruction))
    .collect::<Vec<_>>()
    .join("\n")
}

#[derive(Clone, Copy)]
enum ShippedGuidance {
    HeadReduce,
    HeadNoReduce,
    ToolsOnly,
    Worker,
}

impl ShippedGuidance {
    fn template(self, surface: &str) -> String {
        let base = match self {
            Self::HeadReduce => "head/reduce",
            Self::HeadNoReduce => "head/no_reduce",
            Self::ToolsOnly => "tools_only",
            Self::Worker => "worker",
        };
        format!("{base}/{surface}")
    }

    /// Full and light surfaces teach the same calls. Only the memory clause
    /// adds a tool; the other flags add instructions that don't teach calls.
    fn teaches(self, flags: &TextFlags) -> impl Iterator<Item = &'static str> {
        let (base, memory): (&[&str], bool) = match self {
            Self::HeadReduce => (
                &["ctx_expand", "ctx_search", "ctx_note", "ctx_reduce"],
                true,
            ),
            Self::HeadNoReduce => (&["ctx_expand", "ctx_search", "ctx_note"], true),
            Self::ToolsOnly => (&["ctx_search", "ctx_note"], true),
            Self::Worker => (&["ctx_reduce", "ctx_keep"], false),
        };
        base.iter()
            .copied()
            .chain((memory && flags.memory).then_some("ctx_memory"))
    }
}

fn check_guidance_tools<'a>(
    mut taught: impl Iterator<Item = &'a str>,
    direct: &ToolNames,
    codemode_only: Option<&ToolNames>,
) -> Result<(), CatalogError> {
    if let Some(missing) = taught.find(|tool| !direct.contains(*tool)) {
        let message = if codemode_only.is_some_and(|tools| tools.contains(missing)) {
            format!("no shipped text describes a session where {missing} is not listed for the model directly")
        } else {
            format!("no shipped text describes a session without {missing}")
        };
        return Err(CatalogError::invalid("system_text", message));
    }
    Ok(())
}

fn preflight_digest(
    item: &SystemTextItem,
    config: &CatalogConfig,
    narrowed_text_digest: Option<&str>,
) -> Result<String, CatalogError> {
    let mut value = json!({
        "format": PREFLIGHT_FORMAT,
        "preset": item.preset.as_deref().unwrap_or("head"),
        "params": item.params,
        "config": config.resolved_json(),
        "text_revision": text_revision()?,
    });
    // When the request's `tools` or `direct` removed tools from the reply, the
    // guidance text is chosen for the tools that remain, so two requests with
    // the same text params can resolve to different text. Hash the resolved
    // text into the digest then. A request that removes nothing adds no member,
    // so its digest keeps the bytes it had before these parameters existed.
    if let Some(digest) = narrowed_text_digest {
        value["item_digest"] = json!(digest);
    }
    Ok(sha256_hex_bytes(&jcs_bytes(&value)?))
}

/// A digest of every model-facing string the build ships: every guidance
/// template and fragment (the tools-only texts included), every description,
/// every parameter description, and the generated ICU language names. It sits
/// inside `preflight_digest`, so a deploy that only rewords text still changes
/// the digest a session's owner compares to notice new wording.
pub(crate) fn text_revision() -> Result<String, CatalogError> {
    let definition = definition();
    let value = json!({
        "texts": definition.texts,
        "descriptions": definition.descriptions,
        "parameters": definition.parameter_descriptions,
        "language_names": definition.language_names,
    });
    Ok(sha256_hex_bytes(&jcs_bytes(&value)?))
}

/// The config switches a guidance template may test.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TextFlags {
    pub memory: bool,
    pub dreamer: bool,
    pub caveman: bool,
    pub language: bool,
}

impl TextFlags {
    fn facts(&self) -> Value {
        json!({
            "memory": self.memory,
            "dreamer": self.dreamer,
            "caveman": self.caveman,
            "language": self.language,
        })
    }
}

/// Logical names remain shared with the plugin fixtures; GuidanceSet requires
/// bare ids rather than paths or underscores.
fn guidance_id(name: &str) -> String {
    name.replace(['/', '_'], "-")
}

fn guidance_set() -> Result<&'static GuidanceSet, String> {
    static GUIDANCE: OnceLock<Result<GuidanceSet, String>> = OnceLock::new();
    GUIDANCE
        .get_or_init(|| {
            let set = GuidanceSet::new(
                definition()
                    .texts
                    .iter()
                    .map(|(name, text)| (guidance_id(name), text.clone())),
            )
            .map_err(|error| error.to_string())?;
            let shape = FactsShape::from_json_schema(&json!({
                "type": "object",
                "properties": {
                    "module": {"type": "object", "properties": {
                        "memory": {"type": "boolean"},
                        "dreamer": {"type": "boolean"},
                        "caveman": {"type": "boolean"},
                        "language": {"type": "boolean"}
                    }},
                    "values": {"type": "object", "properties": {
                        "language_directive": {"type": "string"},
                        "override": {"type": "string"}
                    }}
                }
            }))
            .map_err(|error| error.to_string())?;
            // Check inactive branches too: a misspelled fact is a build defect,
            // not guidance that silently vanishes for one configuration.
            set.check(&shape).map_err(|error| error.to_string())?;
            Ok(set)
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Render with module-owned facts only. GuidanceSet inserts values verbatim,
/// including braces and CRLF in a user's override, without escaping or parsing
/// them as template source.
pub(crate) fn render_text(
    name: &str,
    flags: &TextFlags,
    values: &BTreeMap<&str, String>,
) -> Result<String, String> {
    guidance_set()?
        .render(
            &guidance_id(name),
            &json!({"module": flags.facts(), "values": values}),
            RenderLimits::default(),
        )
        .map(|rendered| rendered.text)
        .map_err(|error| error.to_string())
}

// ── Model-key lookup ─────────────────────────────────────────────────────

/// Provider aliases Pi uses for canonical (OpenCode) providers.
const PI_TO_CANONICAL: &[(&str, &str)] =
    &[("openai-codex", "openai"), ("google-antigravity", "google")];
const CANONICAL_TO_PI: &[(&str, &str)] =
    &[("openai", "openai-codex"), ("google", "google-antigravity")];
/// Provider aliases OMP uses; it also renames the OpenCode Zen gateway.
const OMP_TO_CANONICAL: &[(&str, &str)] = &[
    ("openai-codex", "openai"),
    ("google-antigravity", "google"),
    ("opencode-zen", "opencode"),
];
const CANONICAL_TO_OMP: &[(&str, &str)] = &[
    ("openai", "openai-codex"),
    ("google", "google-antigravity"),
    ("opencode", "opencode-zen"),
];

/// Rewrite only the provider prefix (the text before the first `/`).
fn remap_provider(reference: &str, map: &[(&str, &str)]) -> String {
    let Some(slash) = reference.find('/').filter(|slash| *slash > 0) else {
        return reference.to_string();
    };
    let provider = &reference[..slash];
    match map.iter().find(|(from, _)| *from == provider) {
        Some((_, to)) => format!("{to}{}", &reference[slash..]),
        None => reference.to_string(),
    }
}

/// Every spelling of a model reference, canonical first: the plugin's
/// `modelRefLookupOrder` (`packages/plugin/src/shared/harness-provider-map.ts`).
fn model_ref_lookup_order(reference: &str) -> Vec<String> {
    let canonical = remap_provider(
        &remap_provider(reference, OMP_TO_CANONICAL),
        PI_TO_CANONICAL,
    );
    let pi = remap_provider(
        &remap_provider(&canonical, PI_TO_CANONICAL),
        CANONICAL_TO_PI,
    );
    let omp = remap_provider(
        &remap_provider(&canonical, OMP_TO_CANONICAL),
        CANONICAL_TO_OMP,
    );
    let mut refs: Vec<String> = Vec::new();
    for candidate in [canonical, reference.to_string(), pi, omp] {
        if !refs.contains(&candidate) {
            refs.push(candidate);
        }
    }
    refs
}

/// The keys `prompt_surface.models` is searched with, most specific first:
/// the plugin's `modelKeyLookupOrder` (`packages/plugin/src/shared/prompt-surface.ts`).
/// Each provider spelling (paid route before its family) with the full model
/// id, then the bare model id, then both again with the model id cut at its
/// last `-`, and finally `provider/*`.
pub(crate) fn model_key_candidates(model_key: &str) -> Vec<String> {
    let Some(slash) = model_key.find('/') else {
        return Vec::new();
    };
    if slash == 0 || slash == model_key.len() - 1 {
        return Vec::new();
    }
    let provider = &model_key[..slash];
    let family = crate::model_family::provider_family(provider);
    let family_key;
    let lookup = if family == provider {
        model_key
    } else {
        family_key = format!("{family}{}", &model_key[slash..]);
        &family_key
    };
    let mut prefixes: Vec<String> = model_ref_lookup_order(lookup)
        .into_iter()
        .map(|reference| match reference.find('/') {
            Some(at) => reference[..at].to_string(),
            None => reference,
        })
        .collect();
    if family != provider {
        prefixes.insert(0, provider.to_owned());
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut push = |candidate: String| {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    };
    let mut model_id = &model_key[slash + 1..];
    while !model_id.is_empty() {
        for prefix in &prefixes {
            push(format!("{prefix}/{model_id}"));
        }
        push(model_id.to_string());
        match model_id.rfind('-') {
            Some(dash) if dash > 0 => model_id = &model_id[..dash],
            _ => break,
        }
    }
    for prefix in &prefixes {
        push(format!("{prefix}/*"));
    }
    candidates
}

// ── Canonical JSON and digests ───────────────────────────────────────────

fn jcs_bytes(value: &Value) -> Result<Vec<u8>, CatalogError> {
    serde_jcs::to_vec(value).map_err(|error| CatalogError::Internal(error.to_string()))
}

fn sha256_hex(text: &str) -> String {
    sha256_hex_bytes(text.as_bytes())
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// ── Smart notes off, and the reply language ──────────────────────────────

/// `ctx_note`'s schema without the smart-note condition argument.
fn disable_smart_note_schema(schema: &mut Value) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.remove("surface_condition");
        if let Some(filter) = properties.get_mut("filter") {
            filter["description"] = json!("Read filter: all, active, pending, ready, dismissed. Omitted: active session notes plus every current project note; active shows only active-status notes.");
        }
    }
}

/// `ctx_note`'s description without the smart-note sentences.
fn without_smart_note_description(text: &str) -> String {
    text.replace("ready smart notes first, then newest", "newest first")
        .split("\n- surface_condition:")
        .next()
        .unwrap_or_default()
        .split(" surface_condition parks")
        .next()
        .unwrap_or_default()
        .to_string()
}

/// A guidance text without its smart-note sentences, lines and sections.
fn without_smart_note_guidance(text: &str) -> String {
    let plain = text.replace(" A note with a `surface_condition` is left with an outside checker that looks the condition up periodically and returns the note only when it holds.", "")
        .replace("; a `surface_condition` leaves the note with an outside checker that returns it when the condition holds", "");
    let mut smart_section_level = 0;
    plain
        .split('\n')
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            let mentions = [
                "smart note",
                "smart-note",
                "smart_note",
                "surface_condition",
                "outside checker",
            ]
            .iter()
            .any(|term| lower.contains(term));
            let trimmed = line.trim_start();
            let heading_level = trimmed.chars().take_while(|ch| *ch == '#').count();
            if (1..=6).contains(&heading_level)
                && trimmed
                    .chars()
                    .nth(heading_level)
                    .is_some_and(char::is_whitespace)
                && (smart_section_level == 0 || heading_level <= smart_section_level)
            {
                smart_section_level = if mentions { heading_level } else { 0 };
            }
            smart_section_level == 0 && !mentions
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reply-language guidance, or an empty string for an unknown code. The name
/// table comes from the TypeScript ICU capture in the shared definition, not
/// this process's ICU version.
pub(crate) fn primary_language_directive(language: Option<&str>) -> String {
    let code = language.unwrap_or_default().trim().to_ascii_lowercase();
    let Some(name) = definition().language_names.get(&code) else {
        return String::new();
    };
    format!("Use {name} for your natural-language replies to the user unless the user explicitly asks for another language. Keep code, identifiers, file paths, commands, logs, and quoted text verbatim.")
}

#[cfg(test)]
#[path = "catalog/catalog_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "catalog/neutral_text_tests.rs"]
mod neutral_text_tests;

#[cfg(test)]
#[path = "catalog/selection_tests.rs"]
mod selection_tests;

#[cfg(test)]
#[path = "catalog/tool_version_tests.rs"]
mod tool_version_tests;
