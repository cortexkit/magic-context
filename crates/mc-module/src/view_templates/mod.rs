//! Revision-one tool row and page documents.

use serde_json::{json, Value};

use crate::tool_views::ToolView;

mod pages;
mod rows;
#[cfg(test)]
mod tests;

pub(crate) fn template(tool: ToolView) -> Value {
    let mut template = json!({"row": document("tool_row", rows::source(tool))});
    if let Some(page) = pages::source(tool) {
        template["page"] = document("tool_page", page);
    }
    template
}

fn document(profile: &str, source: String) -> Value {
    json!({
        "schema": "occipital.template/1",
        "profile": profile,
        "executionDialect": "1.0",
        "catalog": {
            "version": "1.1",
            "digest": "sha256:91c70fc8da7937f8c1acfa4d7b41c0ac4a716fde3a224d14124b65bcaaedc0e1"
        },
        "reads": [],
        "source": source,
    })
}
