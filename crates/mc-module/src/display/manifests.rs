use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use cortexkit_role_tool_provider::{
    call::SchemaPin,
    errors::invalid_request,
    views::{ViewEntry, ViewManifest, ViewTool, ViewsReply, ViewsRequest, MAX_PINS},
};
use serde_json::Value;
use subc_protocol::ErrorBody;

use crate::{
    catalog,
    tool_views::{ToolView, TEMPLATE_REVISION},
};

struct Published {
    tool: ToolView,
    manifest: ViewManifest,
}

static PUBLISHED: LazyLock<BTreeMap<String, Published>> = LazyLock::new(|| {
    let mut published = BTreeMap::new();
    for (name, tool) in [
        ("ctx_reduce", ToolView::Reduce),
        ("ctx_keep", ToolView::Keep),
        ("ctx_expand", ToolView::Expand),
        ("ctx_search", ToolView::Search),
        ("ctx_memory", ToolView::Memory),
        ("ctx_note", ToolView::Note),
    ] {
        let definition = catalog::definition()
            .tool(name)
            .expect("view tool is defined");
        let digests = catalog::current_digests(definition);
        let record_schema = tool.record_schema();
        let summary = tool.summary();
        record_schema
            .validate()
            .expect("view record schema is valid");
        summary
            .validate_for(&record_schema)
            .expect("view summary is valid");
        for schema in catalog::current_schemas(definition) {
            let binding = ViewTool::new(name, schema, definition.semantics);
            let pin = binding.schema_pin().expect("view tool has a schema pin");
            if published.contains_key(&pin) {
                continue;
            }
            let parsed = SchemaPin::parse(&pin).expect("view uses a tp1 pin");
            assert!(digests.contains(&parsed.schema_digest));
            assert!(catalog::check_pin(&parsed).is_ok());
            let manifest = ViewManifest::new(
                record_schema.clone(),
                tool.reads(),
                crate::view_templates::template(tool),
            )
            .with_tool(binding)
            .with_summary(summary.clone())
            .with_template_revision(TEMPLATE_REVISION);
            assert!(manifest.check_pin(&pin).expect("view binding is valid"));
            published.insert(pin, Published { tool, manifest });
        }
    }
    published
});

pub(crate) fn served(pin: &str) -> Option<ToolView> {
    PUBLISHED.get(pin).map(|view| view.tool)
}

pub(crate) fn answer(arguments: &Value) -> Result<Vec<u8>, ErrorBody> {
    let raw = arguments["pins"]
        .as_array()
        .ok_or_else(|| invalid_request("pins", "expected an array"))?;
    if raw.len() > MAX_PINS {
        return Err(invalid_request("pins", "at most 64 pins"));
    }
    let pins = raw
        .iter()
        .enumerate()
        .map(|(index, pin)| {
            pin.as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid_request(&format!("pins[{index}]"), "expected a string"))
        })
        .collect::<Result<_, _>>()?;
    let request = ViewsRequest::new(pins);
    request.validate()?;
    let distinct = request.pins.iter().collect::<BTreeSet<_>>();
    let views = distinct
        .into_iter()
        .map(|pin| {
            let entry = PUBLISHED.get(pin).map_or(ViewEntry::Unknown, |view| {
                ViewEntry::Manifest(view.manifest.clone())
            });
            (pin.clone(), entry)
        })
        .collect();
    let reply = ViewsReply::new(views);
    Ok(serde_json::to_vec(&reply).expect("views serialize"))
}

#[cfg(test)]
mod tests;
