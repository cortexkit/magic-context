//! A child's plan lists the capability tags of each tool as its provider gave
//! them to Magic Context. The runner fetches the same tools on its own route
//! and refuses the plan (`plan_stale`) when it gets other tags. AFT
//! 0.75 answers by who asks: it adds `output.read/v1` for a runner and leaves
//! it out for every other module, so each code-reading task was refused.
//!
//! The runner calls the tools, so its tags count.

use cortexkit_role_tool_provider::catalog::composition_digest;
use serde_json::{json, Map, Value};

use crate::client::ClientError;

/// Capability tags that say a tool changes files or runs commands.
pub const WRITING_TAGS: &[&str] = &["code.edit/v1", "shell.exec/v1"];

/// `plan` with the tags that the runner got, when its refusal names no other
/// difference. `None` when anything else differs, or when a tag says that the
/// tool changes files or runs commands: a task's child only reads.
pub fn adopted(plan: &Map<String, Value>, refusal: &ClientError) -> Option<Map<String, Value>> {
    if refusal.outcome_unknown || refusal.code.as_deref() != Some("plan_stale") {
        return None;
    }
    let differences = refusal.detail.as_ref()?["differences"].as_array()?;
    if differences.is_empty() {
        return None;
    }
    let mut plan = plan.clone();
    let providers = plan.get_mut("composition")?["providers"].as_array_mut()?;
    for difference in differences {
        if difference["kind"] != "capabilities" {
            return None;
        }
        let mut got: Vec<&str> = difference["got"]
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<_>>()?;
        if got.iter().any(|tag| WRITING_TAGS.contains(tag)) {
            return None;
        }
        got.sort_unstable();
        got.dedup();
        let tool = providers
            .iter_mut()
            .find(|provider| provider["provider"] == difference["provider"])?["tools"]
            .as_array_mut()?
            .iter_mut()
            .find(|tool| tool["name"] == difference["tool"])?;
        tool["capabilities"] = json!(got);
    }
    let digest = composition_digest(plan.get("composition")?).ok()?;
    plan.insert("composition_digest".into(), json!(digest));
    Some(plan)
}
