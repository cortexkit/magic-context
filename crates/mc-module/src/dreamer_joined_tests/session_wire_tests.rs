#[tokio::test]
async fn scheduled_wire_one_line() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::scheduled_wire_one_line(
        super::with_transport,
    )
    .await;
}

#[tokio::test]
async fn scheduled_wire_two_lines() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::scheduled_wire_two_lines(
        super::with_transport,
    )
    .await;
}

#[tokio::test]
async fn fallback_that_cannot_fit_does_not_split_or_lose_the_saved_merge() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::fallback_that_cannot_fit_does_not_split_or_lose_the_saved_merge(super::with_transport).await;
}

#[tokio::test]
async fn account_wait_releases_an_unsent_plan_but_leaves_a_paid_submit_for_finalization() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::account_wait_releases_an_unsent_plan_but_leaves_a_paid_submit_for_finalization(super::with_transport).await;
}

#[tokio::test]
async fn fallback_sees_only_unjudged_memories_and_carried_facts() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::fallback_sees_only_unjudged_memories_and_carried_facts(super::with_transport).await;
}

#[tokio::test]
async fn submit_normalization_accepts_history_refs_in_the_keeper() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::submit_normalization_accepts_history_refs_in_the_keeper(super::with_transport).await;
}

#[tokio::test]
async fn keeper_counts_a_differently_written_ref_as_the_summary_it_names() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::keeper_counts_a_differently_written_ref_as_the_summary_it_names(super::with_transport).await;
}

#[tokio::test]
async fn keeper_stores_a_long_check_as_one_shortened_line() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::keeper_stores_a_long_check_as_one_shortened_line(super::with_transport).await;
}

#[cfg(unix)]
#[tokio::test]
async fn deadline_cancels_the_child_and_keeps_its_last_submit() {
    mc_dreamer::dreamer::tasks::keeper::session::tests::deadline_cancels_the_child_and_keeps_its_last_submit(super::with_transport).await;
}
