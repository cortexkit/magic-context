#[test]
fn a_primer_changed_after_the_run_read_it_is_not_overwritten() {
    mc_dreamer::dreamer::tasks::refresh_primers::tests::a_primer_changed_after_the_run_read_it_is_not_overwritten(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
