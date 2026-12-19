//! The daemon's review of settings (`config.review`), the
//! schema ck-mc declares (built from `assets/settings-schema.json` and the
//! nightly tasks of the installed memory packs), and the checks the schema
//! can't state.
//!
//! The daemon validates every proposal against the schema; the module merges
//! the layers ([`Schema::review_tuple`]), then checks what only it knows:
//! whether a guidance override file exists and holds exactly one
//! `## Magic Context` heading, whether a `module` names a module ck-mc may
//! call, whether a schedule is a cron expression, whether `clock_note` is an
//! interval ck-mc can use, and whether a vault credential id can be read.
//! Each problem is a refusal naming its field. An accepted proposal is
//! described as one change per field that changes.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

use serde_json::Value;
use subc_client_rs::config::{
    ApplyKind, ConfigReviewRefusal, ConfigReviewReply, ConfigReviewRequest, ConfigView,
    FieldChange, Layer, LayerValue, RecordedValue, Schema, ValidationContext,
};

/// Every setting ck-mc knows, with a node under `dreamer.tasks` for every
/// nightly task kind a memory pack may declare. What ck-mc declares is
/// [`schema_value`]: this file with only the installed packs' task kinds
/// named. `rerank_backend` is user-only so an overlay can disable reranking
/// without changing where the backend sends text or a key.
pub(crate) const SCHEMA_JSON: &str = include_str!("../../assets/settings-schema.json");

/// [`SCHEMA_JSON`], parsed: the settings of every task kind. The module page
/// documents this whole set.
pub(crate) fn catalog_value() -> &'static Value {
    static VALUE: OnceLock<Value> = OnceLock::new();
    VALUE.get_or_init(|| serde_json::from_str(SCHEMA_JSON).expect("settings-schema.json parses"))
}

/// The task kinds the installed memory packs declare, set once at startup
/// from ck-mc's record of the last install it acknowledged
/// ([`install_task_kinds`]).
static INSTALLED_TASK_KINDS: OnceLock<BTreeSet<String>> = OnceLock::new();

/// Name the task kinds the installed memory packs declare, before anything
/// reads the schema. The daemon takes ck-mc's schema once per connection, so
/// the list is fixed until ck-mc restarts. Returns `false`, changing nothing,
/// when the schema was already built: it then lists the bundled packs' kinds.
#[cfg(feature = "managed-settings")]
pub fn install_task_kinds(kinds: BTreeSet<String>) -> bool {
    INSTALLED_TASK_KINDS.set(kinds).is_ok() && SCHEMA_VALUE.get().is_none()
}

static SCHEMA_VALUE: OnceLock<Value> = OnceLock::new();

/// The schema ck-mc declares: [`settings_schema`] for the task kinds named
/// at startup, or for the bundled packs' kinds when none were (a test, or a
/// command that runs without the daemon).
pub(crate) fn schema_value() -> &'static Value {
    SCHEMA_VALUE.get_or_init(|| {
        let kinds = INSTALLED_TASK_KINDS
            .get()
            .cloned()
            .unwrap_or_else(crate::memory_profile::bundled_task_kinds);
        settings_schema(&kinds)
    })
}

/// The settings schema for a computer whose memory packs declare the task
/// kinds `kinds`: [`catalog_value`] with only those kinds named under
/// `dreamer.tasks`. A kind ck-mc has no settings for is left out. Every other
/// key under `dreamer.tasks` matches the map's one pattern, whose entry takes
/// a schedule only, so a setting left from a removed pack stays valid and is
/// ignored by every reader.
pub(crate) fn settings_schema(kinds: &BTreeSet<String>) -> Value {
    let mut schema = catalog_value().clone();
    if let Some(tasks) = schema
        .pointer_mut("/properties/dreamer/properties/tasks/properties")
        .and_then(Value::as_object_mut)
    {
        tasks.retain(|kind, _| kinds.contains(kind));
    }
    schema
}

/// The schema as the daemon's rules read it. The file is compiled in, so a
/// schema the rules refuse is a build defect the tests catch.
pub(crate) fn schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        Schema::new(schema_value().clone())
            .expect("the declared settings schema follows the daemon's rules")
    })
}

/// One setting the schema declares: a value, a map, a union or a
/// credential, by its pointer, and whether it can hold a credential.
pub(crate) struct Field {
    pub pointer: String,
    pub secret: bool,
    /// For a map that also names some keys, each a field of its own (the
    /// nightly tasks): those keys. The field then stands for the map's other
    /// entries, each compared and described on its own.
    pub named: Option<BTreeSet<String>>,
}

/// Every field, in schema order.
pub(crate) fn fields() -> &'static [Field] {
    static FIELDS: OnceLock<Vec<Field>> = OnceLock::new();
    FIELDS.get_or_init(|| {
        let mut fields = Vec::new();
        collect_fields(schema_value(), "", &mut fields);
        fields
    })
}

fn collect_fields(node: &Value, path: &str, out: &mut Vec<Field>) {
    let group = node.get("type").and_then(Value::as_str) == Some("object")
        && node.get("x-ck-kind").is_none()
        && node.get("oneOf").is_none();
    let named = node["properties"]
        .as_object()
        .filter(|named| !named.is_empty());
    let patterns = node.get("patternProperties").is_some();
    if group && (!patterns || named.is_some()) {
        for (key, child) in named.into_iter().flatten() {
            collect_fields(child, &super::edit::child(path, key), out);
        }
        if patterns {
            out.push(Field {
                pointer: path.to_owned(),
                secret: holds_credential(node),
                named: Some(
                    named
                        .into_iter()
                        .flatten()
                        .map(|(key, _)| key.clone())
                        .collect(),
                ),
            });
        }
    } else {
        out.push(Field {
            pointer: path.to_owned(),
            secret: holds_credential(node),
            named: None,
        });
    }
}

fn holds_credential(node: &Value) -> bool {
    node.get("x-ck-kind").and_then(Value::as_str) == Some("credential_ref")
        || ["properties", "patternProperties"].iter().any(|key| {
            node[*key]
                .as_object()
                .is_some_and(|children| children.values().any(holds_credential))
        })
        || node["oneOf"]
            .as_array()
            .is_some_and(|branches| branches.iter().any(holds_credential))
}

/// Review the proposed layers against the view in force. `user_path` is the
/// declared user file, beside which a relative guidance override path is
/// read.
pub fn review(request: &ConfigReviewRequest, user_path: &Path) -> ConfigReviewReply {
    let module_id = request.layers.first().map_or_else(
        || crate::MODULE_ID.to_owned(),
        |layer| layer.module_id.clone(),
    );
    let project_id = request
        .layers
        .iter()
        .find_map(|layer| layer.project_id.clone());
    let refuse = |refusals: Vec<(String, String, String)>| {
        let refusals = refusals
            .into_iter()
            .map(|(code, path, reason)| {
                let mut refusal = ConfigReviewRefusal::new(code, vec![path], vec![reason]);
                refusal.project_id = project_id.clone();
                refusal
            })
            .collect();
        ConfigReviewReply::new(vec![], refusals)
    };
    let mut layers = Vec::new();
    for snapshot in &request.layers {
        let Some(bytes) = &snapshot.bytes else {
            continue;
        };
        let Some(layer) = snapshot.layer.known_layer() else {
            return refuse(vec![(
                "layer_forbidden".into(),
                String::new(),
                "a settings layer of a kind ck-mc does not know".into(),
            )]);
        };
        match parse_layer(bytes) {
            Ok(value) => layers.push(LayerValue::new(layer, value)),
            Err(error) => {
                return refuse(vec![(
                    "value_invalid".into(),
                    String::new(),
                    format!(
                        "the {} settings are not valid JSONC: {error}",
                        layer_name(layer)
                    ),
                )])
            }
        }
    }
    layers.sort_by_key(|layer| layer.layer);
    let context = ValidationContext::new(module_id.clone(), project_id.clone());
    let tuple = match schema().review_tuple(&layers, &context) {
        Ok(tuple) => tuple,
        Err(refusal) => {
            let code = serde_json::to_value(refusal.code)
                .ok()
                .and_then(|code| code.as_str().map(str::to_owned))
                .unwrap_or_else(|| "value_invalid".into());
            let reason = format!("{}: {}", setting(&refusal.path), why(&code));
            return refuse(vec![(code, refusal.path, reason)]);
        }
    };
    let problems = checks(&tuple.effective, user_path);
    if !problems.is_empty() {
        return refuse(
            problems
                .into_iter()
                .map(|(path, reason)| ("value_invalid".into(), path, reason))
                .collect(),
        );
    }
    let mut changes = changes(
        &module_id,
        request.base.as_ref(),
        &tuple.effective,
        &tuple.sources,
    );
    for change in &mut changes {
        change.project_id = project_id.clone();
    }
    ConfigReviewReply::new(changes, vec![])
}

/// Snapshots contain the original file bytes, including comments and a BOM.
pub(super) fn parse_layer(bytes: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let json = subc_jsonc::jsonc_to_json(text.strip_prefix('\u{feff}').unwrap_or(text))?;
    let value: Value = serde_json::from_str(&json).map_err(|error| error.to_string())?;
    if !value.is_object() {
        return Err("expected an object".to_owned());
    }
    Ok(value)
}

fn layer_name(layer: Layer) -> &'static str {
    match layer {
        Layer::User => "user",
        Layer::Workspace => "workspace",
        Layer::Project => "project",
        _ => "default",
    }
}

fn setting(pointer: &str) -> String {
    if pointer.is_empty() {
        "the settings".to_owned()
    } else {
        pointer.to_owned()
    }
}

fn why(code: &str) -> &'static str {
    match code {
        "layer_forbidden" => "may only be set in the user's settings file",
        "bound_violated" => "breaks a bound a lower layer sets",
        "credential_shared" => "names a credential this layer may not use",
        "schema_invalid" => "the schema ck-mc declares is not valid",
        _ => "not a value this setting takes (see its description in ck-mc's settings schema)",
    }
}

/// What the schema can't state, each as the field's pointer and why it is
/// refused.
pub(crate) fn checks(effective: &Value, user_path: &Path) -> Vec<(String, String)> {
    let mut problems = Vec::new();
    let text = |pointer: &str| effective.pointer(pointer).and_then(Value::as_str);
    if let Some(configured) =
        text("/prompt_surface/guidance_override_path").filter(|path| !path.is_empty())
    {
        let path = super::guidance_override_path(configured, user_path);
        if let Err(why) = super::guidance_file(&path) {
            problems.push((
                "/prompt_surface/guidance_override_path".to_owned(),
                format!("the guidance override file {} {why}", path.display()),
            ));
        }
    }
    for pointer in ["/embedding/module", "/rerank_backend/module"] {
        if let Some(id) = text(pointer) {
            if crate::search::rerank::module_id(id).is_none() {
                problems.push((
                    pointer.to_owned(),
                    format!("{id:?} is not a module id such as \"synapse\" or fed:<fingerprint>:<module id> with a fingerprint of 32 lowercase hex characters"),
                ));
            }
        }
    }
    if let Some(note) = effective.get("clock_note").filter(|note| *note != "off") {
        if let Err(why) = crate::clock_note::parse_interval(note) {
            problems.push(("/clock_note".to_owned(), why));
        }
    }
    // Every entry under `dreamer.tasks`, a kind no installed pack declares
    // included: the schema gives each a schedule.
    let tasks = effective
        .pointer("/dreamer/tasks")
        .and_then(Value::as_object);
    for kind in tasks.into_iter().flat_map(|tasks| tasks.keys()) {
        let pointer = format!("{}/schedule", super::edit::child("/dreamer/tasks", kind));
        if let Some(schedule) = text(&pointer) {
            let schedule = schedule.trim();
            if !schedule.is_empty() && crate::dreamer::cron::Cron::parse(schedule).is_none() {
                problems.push((
                    pointer,
                    format!("{schedule:?} is not a five-field cron expression"),
                ));
            }
        }
    }
    for pointer in ["/embedding/api_key", "/rerank_backend/api_key"] {
        if let Some(id) = text(&format!("{pointer}/key/vault_ref")) {
            if !super::convert::vault_id(id) {
                problems.push((
                    pointer.to_owned(),
                    "a vault credential id ck-mc can read is printable ASCII without spaces or braces".to_owned(),
                ));
            }
        }
    }
    problems
}

/// One change per field whose value or source differs between the view in
/// force and the reviewed effective settings. A field that can hold a
/// credential is recorded by digest only. Each entry of a map that also names
/// some keys is a field of its own.
pub(crate) fn changes(
    module_id: &str,
    base: Option<&ConfigView>,
    effective: &Value,
    sources: &std::collections::BTreeMap<String, Layer>,
) -> Vec<FieldChange> {
    let mut changes = Vec::new();
    for field in fields() {
        let pointers = match &field.named {
            None => vec![field.pointer.clone()],
            Some(named) => {
                let keys = |value: Option<&Value>| {
                    value
                        .and_then(|value| value.pointer(&field.pointer))
                        .and_then(Value::as_object)
                        .into_iter()
                        .flat_map(|map| map.keys().cloned())
                        .collect::<BTreeSet<_>>()
                };
                let mut others = keys(base.map(|base| &base.effective));
                others.extend(keys(Some(effective)));
                others
                    .iter()
                    .filter(|key| !named.contains(*key))
                    .map(|key| super::edit::child(&field.pointer, key))
                    .collect()
            }
        };
        for pointer in pointers {
            if let Some(change) =
                change(module_id, base, effective, sources, &pointer, field.secret)
            {
                changes.push(change);
            }
        }
    }
    changes
}

fn change(
    module_id: &str,
    base: Option<&ConfigView>,
    effective: &Value,
    sources: &std::collections::BTreeMap<String, Layer>,
    pointer: &str,
    secret: bool,
) -> Option<FieldChange> {
    let old = base
        .and_then(|base| base.effective.pointer(pointer))
        .cloned()
        .unwrap_or(Value::Null);
    let new = effective.pointer(pointer).cloned().unwrap_or(Value::Null);
    let old_source = base.map_or(Layer::Default, |base| source(&base.sources, pointer));
    let new_source = source(sources, pointer);
    if old == new && old_source == new_source {
        return None;
    }
    let record = |value: &Value| {
        if secret && !value.is_null() {
            RecordedValue::redacted(value).unwrap_or_else(|_| RecordedValue::new(Value::Null))
        } else {
            RecordedValue::new(value.clone())
        }
    };
    let mut change = FieldChange::new(
        module_id,
        pointer.to_owned(),
        record(&old),
        record(&new),
        ApplyKind::Live,
    );
    change.old_source = old_source;
    change.new_source = new_source;
    Some(change)
}

/// The layer a field's value comes from: the highest layer among its
/// parts, the schema's default when nothing sets it.
fn source(sources: &std::collections::BTreeMap<String, Layer>, pointer: &str) -> Layer {
    let nested = format!("{pointer}/");
    sources
        .iter()
        .filter(|(path, _)| *path == pointer || path.starts_with(&nested))
        .map(|(_, layer)| *layer)
        .max()
        .unwrap_or(Layer::Default)
}
