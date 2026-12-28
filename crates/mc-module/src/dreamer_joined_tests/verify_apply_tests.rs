#[test]
fn a_confirmation_without_usable_cites_counts_as_a_skip_and_says_why() {
    mc_dreamer::dreamer::tasks::verify::apply::tests::a_confirmation_without_usable_cites_counts_as_a_skip_and_says_why(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
