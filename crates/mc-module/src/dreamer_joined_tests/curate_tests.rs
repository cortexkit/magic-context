#[test]
fn protected_memories_are_shown_as_protected_and_never_changed() {
    mc_dreamer::dreamer::tasks::curate::tests::protected_memories_are_shown_as_protected_and_never_changed(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
