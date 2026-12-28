//! Dreamer scenarios that cross into the module's serving surfaces.

mod bench_wire_tests;
mod classify_tests;
mod compress_cues_tests;
mod curate_tests;
mod curate_workspace_tests;
mod engine_tests;
mod facts_wire_tests;
mod history_tools_wire_tests;
mod keeper_finalize_tests;
mod keeper_offers_tests;
mod keeper_page_tests;
pub(crate) mod keeper_proposals_tests;
mod keeper_route_wire_tests;
mod keeper_siblings_tests;
mod lab_wire_tests;
mod lift_workspace_tests;
mod maintain_docs_tests;
mod map_memories_tests;
mod ordinary_catalog_wire_tests;
mod placement_wire_tests;
mod proposal_samples_tests;
pub(crate) mod proposal_tests;
mod reflect_events_tests;
mod refresh_primers_tests;
mod rerank_lab_tests;
mod retire_tests;
mod review_user_memories_tests;
mod roots_tests;
mod run_error_wire_tests;
mod second_look_wire_tests;
mod session_wire_tests;
mod sidekick_catalog_wire_tests;
mod verify_apply_tests;
mod verify_tests;

use mc_dreamer::dreamer::run::tests::Client;

/// A scripted runner whose tool turns and catalog replies use the module's
/// actual transport handlers.
fn with_transport(client: &mut Client) {
    client.keeper_tool = Some(|bytes, keeper, route| {
        Box::pin(async move {
            crate::transport::keeper_tool(bytes, keeper, route, false, &mut None).await
        })
    });
    client.lab_tool = Some(|bytes, lab| Box::pin(crate::transport::lab_tool(bytes, lab, false)));
    client.decode_catalog = Some(crate::transport::decode_tool_catalog);
}
