#[test]
fn a_change_that_fails_a_check_leaves_the_memory_as_it_is_and_says_why() {
    mc_dreamer::dreamer::tasks::curate_workspace::tests::a_change_that_fails_a_check_leaves_the_memory_as_it_is_and_says_why(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
