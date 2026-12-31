//! Shared tool-catalog definition and the settings used to serve it.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const DEFINITION_JSON: &str = include_str!("../../mc-module/assets/tool_catalog_v1.json");
pub const TOOLS_ONLY_FULL: &str = include_str!("../../mc-module/assets/catalog_tools_only.txt");
pub const TOOLS_ONLY_LIGHT: &str =
    include_str!("../../mc-module/assets/catalog_tools_only_light.txt");

/// The `format` the shared definition must declare. A file declaring anything
/// else was written for a different layout, and loading it fails.
const DEFINITION_FORMAT: &str = "magic-context/tool-catalog-definition/1";

/// The one param a `dreamer` text item carries: the task's whole system
/// prompt, which the answer serves back unchanged.
pub const DREAMER_TEXT_PARAM: &str = "text";

/// Fleet roles. Compaction is selected separately by the frozen composition,
/// never inferred from a preset name (including a transitional alias).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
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
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Worker => "worker",
            Self::Reader => "reader",
            Self::Session => "session",
            Self::Dreamer => "dreamer",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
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

    pub fn tools(self, compacting: bool) -> &'static [String] {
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

    pub fn serves(self, name: &str, compacting: bool) -> bool {
        self.tools(compacting).iter().any(|tool| tool == name)
    }

    pub fn clean_slate(self) -> bool {
        self == Self::Session
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityGuideDefinition {
    pub title: String,
    pub summary: String,
}

/// One tool as the shared definition declares it.
#[derive(Debug, Deserialize)]
pub struct ToolDefinition {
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
pub struct Definition {
    format: String,
    /// In catalog order.
    pub tools: Vec<ToolDefinition>,
    /// Allowed tools by preset, before config and request filtering.
    pub preset_tools: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    /// Transitional input spellings, shared with the TypeScript generator.
    pub preset_aliases: BTreeMap<String, String>,
    /// Descriptions by surface and tool, with separate non-compacting overrides.
    pub descriptions: Value,
    /// `{full: {tool: {param: text}}, light: ...}`.
    pub parameter_descriptions: Value,
    /// Guidance templates and the fragments they include, by name.
    pub texts: BTreeMap<String, String>,
    /// English-plus-endonym names captured from the TypeScript ICU runtime.
    pub language_names: BTreeMap<String, String>,
}

/// The shared definition, parsed once. The files are compiled in, so a
/// malformed one is a build defect the tests catch before it ships.
pub fn definition() -> &'static Definition {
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
    pub fn tool(&self, name: &str) -> Option<&ToolDefinition> {
        self.tools.iter().find(|tool| tool.name == name)
    }

    pub fn description(&self, surface: Surface, tool: &str) -> Option<&str> {
        self.descriptions
            .get(surface.as_str())
            .and_then(|table| table.get(tool))
            .and_then(Value::as_str)
    }

    pub fn parameter_description(&self, surface: Surface, tool: &str, param: &str) -> Option<&str> {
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
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "light" => Some(Self::Light),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Light => "light",
        }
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
    pub local_project_memory: bool,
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

/// Reply-language guidance, or an empty string for an unknown code. The name
/// table comes from the TypeScript ICU capture in the shared definition, not
/// this process's ICU version.
pub fn primary_language_directive(language: Option<&str>) -> String {
    let code = language.unwrap_or_default().trim().to_ascii_lowercase();
    let Some(name) = definition().language_names.get(&code) else {
        return String::new();
    };
    format!("Use {name} for your natural-language replies to the user unless the user explicitly asks for another language. Keep code, identifiers, file paths, commands, logs, and quoted text verbatim.")
}
impl CatalogConfig {
    pub fn resolved_json(&self) -> Value {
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
        if self.local_project_memory {
            resolved["local_project_memory"] = json!(true);
        }
        if !self.user_commands {
            resolved["user_commands"] = json!(false);
        }
        resolved
    }
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
