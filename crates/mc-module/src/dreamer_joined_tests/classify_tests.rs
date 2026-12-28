#[test]
fn applying_never_overwrites_a_memory_changed_or_retired_since_the_batch_read_it() {
    mc_dreamer::dreamer::tasks::classify::tests::applying_never_overwrites_a_memory_changed_or_retired_since_the_batch_read_it(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
