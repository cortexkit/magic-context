#[test]
fn every_check_drops_a_learning_that_fails_it_with_its_reason() {
    mc_dreamer::dreamer::tasks::reflect_events::tests::every_check_drops_a_learning_that_fails_it_with_its_reason(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
