#[tokio::test]
async fn history_references_stay_short_from_prompt_to_saved_verdict() {
    mc_dreamer::dreamer::lab::tests::history_tools::history_references_stay_short_from_prompt_to_saved_verdict(super::with_transport).await;
}

#[tokio::test]
async fn submit_requires_bounded_reasoning_for_removals_but_not_keep_and_refuses_them_alone() {
    mc_dreamer::dreamer::lab::tests::history_tools::submit_requires_bounded_reasoning_for_removals_but_not_keep_and_refuses_them_alone(super::with_transport).await;
}

#[tokio::test]
async fn submit_confirmation_off_preserves_the_reply_and_file_shape() {
    mc_dreamer::dreamer::lab::tests::history_tools::submit_confirmation_off_preserves_the_reply_and_file_shape(super::with_transport).await;
}

#[tokio::test]
async fn submit_record_challenges_include_bounded_origins_and_relevant_summaries_and_settle_once() {
    mc_dreamer::dreamer::lab::tests::history_tools::submit_record_challenges_include_bounded_origins_and_relevant_summaries_and_settle_once(super::with_transport).await;
}

#[tokio::test]
async fn submit_record_merge_resent_without_text_is_unchanged() {
    mc_dreamer::dreamer::lab::tests::history_tools::submit_record_merge_resent_without_text_is_unchanged(super::with_transport).await;
}
