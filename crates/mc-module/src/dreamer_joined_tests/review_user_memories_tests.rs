#[test]
fn a_promotion_needs_enough_shown_pending_observations() {
    mc_dreamer::dreamer::tasks::review_user_memories::tests::a_promotion_needs_enough_shown_pending_observations(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}

#[test]
fn an_update_needs_a_live_shown_memory_unchanged_since_the_review_read_it() {
    mc_dreamer::dreamer::tasks::review_user_memories::tests::an_update_needs_a_live_shown_memory_unchanged_since_the_review_read_it(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
