//! The plan a code-reading dreamer run creates its child with.
//!
//! Some task kinds judge memories against the project's files (verify a
//! memory, map it to the files that back it). Their child gets tools: the
//! `reader` preset (read and search, no shell and no edits) of a tool
//! provider, in the folder the batch reads. Its system prompt comes from
//! Magic Context itself, as the plan's
//! one system-text item, because a runner admits no inline system prompt
//! next to a plan. The item carries the prompt in its own params and Magic
//! Context's catalog serves it back as sent, so the text needs no state in
//! the module and survives a module restart between the send and the
//! runner's fetch.
//!
//! A runner fetches each item of a plan itself, under the child's scope, and
//! freezes what it fetched. Before that it checks the plan's composition:
//! every provider the items name, with the tools each serves, in canonical
//! order, and the composition's digest. Thalamus and Broca both refuse
//! a plan without them, and refuse one whose provider set differs from the
//! items'. This module learns the reader's tools by fetching the same catalog
//! first, under the same scope ([`reader_tools`] checks that answer).
//!
//! Which module is the reader is decided by capability, never by its name
//! ([`select_reader`]), as Prefrontal core chooses its workers' repository
//! reader: every module the daemon lists as a tool provider is asked, in
//! module-id order, which presets it serves, and one that lists `reader` is
//! asked for that catalog. The first whose reader catalog reads code
//! (`code.read/v1`) and offers nothing that changes the project is chosen.
//! Without one, a task that reads code does not run. A provider that can
//! confine its reader to the project folder is asked for that reader only
//! ([`Reader`]).

mod provider_wait;
mod reader;
pub(crate) use crate::summary::runner_tags;
pub(crate) use runner_tags::WRITING_TAGS;
#[cfg(test)]
#[path = "plan/runner_tags_tests.rs"]
mod runner_tags_tests;

pub use reader::Reader;

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_tool_provider::catalog::{
    check_presets, composition_digest, serves_call_mode, system_text_digest, CatalogAnswer,
    CatalogRequest, SystemTextAnswer, SystemTextItem,
};
use cortexkit_role_tool_provider::CallMode;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::client::{Child, RunnerClient};

/// The fleet's reader role, which a tool provider serves as read and search
/// tools only. Providers name the canonical roles alike, so it is Magic
/// Context's own.
pub fn reader_preset() -> &'static str {
    mc_ports::catalog_definition::Preset::Reader.as_str()
}

pub(super) const SIDEKICK_PROVIDER: &str = "prefrontal";
pub(super) const SIDEKICK_NAME: &str = "sidekick";
const SIDEKICK_PRESET: &str = "sidekick";

pub(super) struct Sidekick {
    pub tool: ReaderTool,
    pub item: Value,
    pub guidance: String,
    pub guidance_digests: Value,
    pub catalog_digest: String,
}

/// The digests a provider sent with its guidance, as the lab records them.
pub(super) fn guidance_digests(guidance: &SystemTextAnswer) -> Value {
    json!({"item_digest":guidance.item_digest,"preflight_digest":guidance.preflight_digest,
        "composition_digest":guidance.composition_digest})
}

/// The lab may fetch only a preset that offers exactly the read-only research
/// tool. The plan's `composition` records the fetched tool names; it does not filter them.
pub(super) async fn sidekick_tool<C: RunnerClient>(
    client: &C,
    child: &Child,
    default_root: Option<&str>,
    deadline: Instant,
) -> Result<Sidekick, String> {
    let error = |reason: &str| format!("sidekick unavailable from {SIDEKICK_PROVIDER}: {reason}");
    let available = |providers: &[String]| providers.iter().any(|id| id == SIDEKICK_PROVIDER);
    let providers = client
        .tool_providers()
        .await
        .map_err(|e| error(&format!("listing tool providers failed: {e}")))?;
    if !available(&providers) {
        provider_wait::retry(
            client,
            Some(SIDEKICK_PROVIDER),
            Some(deadline),
            error("not installed or not ready as a tool provider"),
            |providers| std::future::ready(available(&providers).then_some(())),
        )
        .await?;
    }
    let listing = client
        .tool_catalog(child, SIDEKICK_PROVIDER, &CatalogRequest::default())
        .await
        .map_err(|e| error(&format!("listing presets failed: {e}")))?;
    if !listing.lists_preset(SIDEKICK_PRESET) {
        return Err(error(&format!(
            "did not list the {SIDEKICK_PRESET:?} preset (listed {:?})",
            listing.presets
        )));
    }
    let mut request = CatalogRequest::default()
        .with_preset(SIDEKICK_PRESET)
        .with_system_text(SystemTextItem::default().with_preset(SIDEKICK_PRESET));
    if let Some(root) = default_root {
        request.params.insert("default_root".into(), json!(root));
    }
    let catalog = client
        .lab_tool_catalog(child, SIDEKICK_PROVIDER, &request)
        .await
        .map_err(|e| {
            if default_root.is_some() && e.is_invalid_request_field("params.default_root") {
                e.message
            } else {
                error(&format!(
                    "fetching the {SIDEKICK_PRESET:?} preset failed: {e}"
                ))
            }
        })?;
    if check_presets(&catalog, Some(SIDEKICK_PRESET)).is_err() {
        return Err(error(&format!(
            "did not answer with its {SIDEKICK_PRESET:?} preset (listed presets {:?})",
            catalog.presets
        )));
    }
    let [tool] = catalog.tools.as_slice() else {
        return Err(error(&format!(
            "expected only {SIDEKICK_NAME}, found {:?}",
            catalog
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>()
        )));
    };
    if tool.name != SIDEKICK_NAME {
        return Err(error(&format!(
            "expected only {SIDEKICK_NAME}, found {:?}",
            tool.name
        )));
    }
    if !serves_call_mode(tool, &CallMode::Classic) {
        return Err(error("sidekick does not admit direct tool calls"));
    }
    let guidance = catalog
        .system_text
        .ok_or_else(|| error("catalog did not return system_text guidance"))?;
    let guidance_digests = guidance_digests(&guidance);
    let text = guidance
        .text
        .filter(|text| !text.is_empty())
        .ok_or_else(|| error("catalog system_text.text guidance is empty or absent"))?;
    if guidance.tool_names.as_deref() != Some(std::slice::from_ref(&tool.name)) {
        return Err(error(&format!(
            "catalog system_text.tool_names differs from the served tool {:?}: {:?}",
            tool.name, guidance.tool_names
        )));
    }
    if system_text_digest(&text) != guidance.item_digest {
        return Err(error(
            "catalog system_text.item_digest does not match its text",
        ));
    }
    Ok(Sidekick {
        tool: ReaderTool {
            name: tool.name.clone(),
            capabilities: tool.capabilities.clone(),
        },
        item: json!({"provider": SIDEKICK_PROVIDER, "preset": request.preset, "params": request.params}),
        guidance: text,
        guidance_digests,
        catalog_digest: catalog.catalog_digest,
    })
}

/// The capability tag of a tool that returns file contents
/// (`cortexkit_role_tool_provider::DEFINED_CAPABILITY_TAGS`): a reader
/// without one can't read the code a memory names.
const CODE_READ: &str = "code.read/v1";

/// The child identity the reader choice asks each provider's catalog under:
/// no run has a child yet when the choice is made.
const SELECT_HARNESS: &str = "magic-context";
const SELECT_SESSION: &str = "mc-dream:reader";

/// Tools that change files or run commands. A reader catalog that offers any
/// is refused: a dreamer child only reads, whatever the provider's preset
/// happens to serve.
const WRITING_TOOLS: &[&str] = &[
    "bash",
    "edit",
    "write",
    "delete",
    "move",
    "apply_patch",
    "ast_replace",
];
/// One tool the reader serves, as the composition lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaderTool {
    pub name: String,
    pub capabilities: Vec<String>,
}

/// The tools of `provider`'s answer to a `reader` catalog request. Refused
/// when the answer is not that preset's (it lists the provider's presets,
/// which only an answer to a request without one does), offers no tool
/// tagged [`CODE_READ`], or offers any tool that could change the project.
pub fn reader_tools(provider: &str, answer: &CatalogAnswer) -> Result<Vec<ReaderTool>, String> {
    if check_presets(answer, Some(reader_preset())).is_err() {
        return Err(format!(
            "{provider} did not answer with its {} preset",
            reader_preset()
        ));
    }
    if answer.tools.is_empty() {
        return Err(format!("{provider} served no {} tools", reader_preset()));
    }
    let mut tools = Vec::with_capacity(answer.tools.len());
    for tool in &answer.tools {
        if WRITING_TOOLS.contains(&tool.name.as_str()) {
            return Err(format!(
                "{provider}'s {} catalog offers {}, which changes the project",
                reader_preset(),
                tool.name
            ));
        }
        if let Some(tag) = tool
            .capabilities
            .iter()
            .find(|tag| WRITING_TAGS.contains(&tag.as_str()))
        {
            return Err(format!(
                "{provider}'s {} tool {} is tagged {tag}",
                reader_preset(),
                tool.name
            ));
        }
        tools.push(ReaderTool {
            name: tool.name.clone(),
            capabilities: tool.capabilities.clone(),
        });
    }
    if !tools
        .iter()
        .any(|tool| tool.capabilities.iter().any(|tag| tag == CODE_READ))
    {
        return Err(format!(
            "{provider}'s {} catalog has no tool tagged {CODE_READ}",
            reader_preset()
        ));
    }
    Ok(tools)
}

/// The tool provider a code-reading run in `root` reads with: the first, by
/// module id, of the modules the daemon lists as ready tool providers that
/// list the `reader` preset in their catalog for `root` and whose `reader`
/// catalog passes [`reader_tools`]. A preset is asked for only of a provider
/// that lists it, as the tool-provider role requires. Magic Context's own
/// module is never asked: it serves the plan's text, not code. `Err` says
/// what was missing, naming each provider asked and why it was passed over.
///
/// When a provider that can confine its reader fails, or one can't be asked
/// whether it can, only another confined reader may take its place.
/// Otherwise a brief outage would give the run's children tools that read
/// any file on the computer.
pub(crate) async fn select_reader<C: RunnerClient>(
    client: &C,
    root: &str,
) -> Result<Reader, String> {
    select_reader_before(client, root, None).await
}

pub(super) async fn select_reader_before<C: RunnerClient>(
    client: &C,
    root: &str,
    deadline: Option<Instant>,
) -> Result<Reader, String> {
    let candidates = client.tool_providers().await.map_err(|error| {
        format!("no code-reading tools: listing the tool providers failed: {error}")
    })?;
    let child = &Child {
        session: SessionRef::new(crate::MODULE_ID, SELECT_HARNESS, SELECT_SESSION),
        project_root: Some(root.to_owned()),
        payer: crate::client::Payer::Unnamed,
    };
    match select_ready_reader(client, child, candidates, deadline).await {
        Ok(reader) => Ok(reader),
        Err(error) => {
            provider_wait::retry(client, None, deadline, error, |providers| async move {
                select_ready_reader(client, child, providers, deadline)
                    .await
                    .ok()
            })
            .await
        }
    }
}

async fn select_ready_reader<C: RunnerClient>(
    client: &C,
    child: &Child,
    mut candidates: Vec<String>,
    deadline: Option<Instant>,
) -> Result<Reader, String> {
    candidates.retain(|module| module != crate::MODULE_ID);
    candidates.sort();
    candidates.dedup();
    if candidates.is_empty() {
        return Err(format!(
            "no code-reading tools: no module provides {}",
            cortexkit_role_tool_provider::PROVIDES
        ));
    }
    let mut passed_over = Vec::new();
    let mut only_confined = false;
    for candidate in candidates {
        match client
            .tool_catalog(child, &candidate, &CatalogRequest::default())
            .await
        {
            Ok(listing) if listing.lists_preset(reader_preset()) => {}
            Ok(_) => {
                passed_over.push(format!("{candidate} serves no {} preset", reader_preset()));
                continue;
            }
            Err(error) => {
                passed_over.push(format!("{candidate}: {error}"));
                continue;
            }
        }
        let reader = match Reader::describe(client, child, &candidate).await {
            Ok(reader) => reader,
            Err(error) => {
                only_confined = true;
                passed_over.push(format!("{candidate}: {error}"));
                continue;
            }
        };
        if only_confined && !reader.is_confined() {
            passed_over.push(format!(
                "{candidate} can't confine its reader to the project folder"
            ));
            continue;
        }
        only_confined |= reader.is_confined();
        match reader.catalog(client, child, deadline).await {
            Ok(answer) => match reader_tools(&candidate, &answer) {
                Ok(_) => return Ok(reader),
                Err(refusal) => passed_over.push(refusal),
            },
            Err(error) => passed_over.push(format!("{candidate}: {error}")),
        }
    }
    Err(format!(
        "no code-reading tools: no tool provider serves a {} catalog with a {CODE_READ} tool and nothing that changes the project ({})",
        reader_preset(),
        passed_over.join("; ")
    ))
}

/// The plan for a child that reads with `tools` of `reader` under
/// `system`. `module_id` is Magic Context's own module, which serves that
/// text.
pub fn plan(
    tools: &[ReaderTool],
    reader: &Reader,
    module_id: &str,
    system: &str,
) -> Result<Value, String> {
    let composition = composition(tools, reader.provider(), module_id)?;
    let digest = composition_digest(&composition).map_err(|error| error.to_string())?;
    Ok(json!({
        "composition": composition,
        "composition_digest": digest,
        "step_transform_items": [],
        "system_text_items": [{
            "params": {mc_ports::catalog_definition::DREAMER_TEXT_PARAM: system},
            // Magic Context's text-only role for a dreamer child.
            "preset": mc_ports::catalog_definition::Preset::Dreamer.as_str(),
            "provider": module_id,
        }],
        "tool_items": [reader.item()],
    }))
}

/// The composition Thalamus and Broca check: providers sorted by name, each one's
/// tools sorted by name with their capabilities sorted, and no repeats.
/// Magic Context is listed with no tools, since its item is text only.
fn composition(tools: &[ReaderTool], provider: &str, module_id: &str) -> Result<Value, String> {
    let mut reader: Vec<ReaderTool> = tools.to_vec();
    reader.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(pair) = reader.windows(2).find(|pair| pair[0].name == pair[1].name) {
        return Err(format!("{provider} listed the tool {} twice", pair[0].name));
    }
    let reader: Vec<Value> = reader
        .into_iter()
        .map(|mut tool| {
            tool.capabilities.sort();
            tool.capabilities.dedup();
            json!({"capabilities": tool.capabilities, "name": tool.name})
        })
        .collect();
    let mut providers = vec![
        json!({"provider": provider, "tools": reader}),
        json!({"provider": module_id, "tools": []}),
    ];
    providers.sort_by(|a, b| a["provider"].as_str().cmp(&b["provider"].as_str()));
    if providers[0]["provider"] == providers[1]["provider"] {
        return Err(format!("{module_id} can't also be the reader"));
    }
    Ok(json!({"providers": providers, "step_transform_items": []}))
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "plan/provider_wait_tests.rs"]
mod provider_wait_tests;
