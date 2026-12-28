#[test]
fn module_sidekick_catalog_decodes_both_recorded_replies() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::module_sidekick_catalog_decodes_both_recorded_replies(crate::transport::decode_tool_catalog);
}

#[tokio::test]
async fn sidekick_lab_sends_verbatim_guidance_and_records_catalog_facts() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::sidekick_lab_sends_verbatim_guidance_and_records_catalog_facts(super::with_transport).await;
}

#[tokio::test]
async fn sidekick_lab_refuses_missing_system_text() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::sidekick_lab_refuses_missing_system_text(super::with_transport).await;
}

#[tokio::test]
async fn sidekick_lab_refuses_empty_guidance_text() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::sidekick_lab_refuses_empty_guidance_text(super::with_transport).await;
}

#[tokio::test]
async fn sidekick_lab_refuses_nonmatching_guidance_names() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::sidekick_lab_refuses_nonmatching_guidance_names(super::with_transport).await;
}

#[tokio::test]
async fn sidekick_lab_refuses_mismatching_item_digest() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::sidekick_lab_refuses_mismatching_item_digest(super::with_transport).await;
}

#[tokio::test]
async fn sidekick_lab_refuses_a_reply_missing_item_digest() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::sidekick_lab_refuses_a_reply_missing_item_digest(super::with_transport).await;
}

#[tokio::test]
async fn sidekick_lab_refuses_every_recorded_default_root_error_verbatim() {
    mc_dreamer::dreamer::lab::tests::sidekick_catalog_tests::sidekick_lab_refuses_every_recorded_default_root_error_verbatim(super::with_transport, crate::transport::sidekick_catalog_refusal_from_wire).await;
}
