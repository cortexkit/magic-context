#[test]
fn documents_that_changed_while_the_run_read_them_propose_nothing_and_keep_the_watermark() {
    mc_dreamer::dreamer::tasks::maintain_docs::tests::documents_that_changed_while_the_run_read_them_propose_nothing_and_keep_the_watermark(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
