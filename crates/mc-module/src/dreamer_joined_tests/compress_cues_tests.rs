#[test]
fn applying_never_writes_a_cue_for_a_memory_changed_or_retired_since_the_batch_read_it() {
    mc_dreamer::dreamer::tasks::compress_cues::tests::applying_never_writes_a_cue_for_a_memory_changed_or_retired_since_the_batch_read_it(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}

#[test]
fn a_prohibition_cannot_lose_its_polarity_when_the_cue_is_refused() {
    mc_dreamer::dreamer::tasks::compress_cues::tests::a_prohibition_cannot_lose_its_polarity_when_the_cue_is_refused(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
