#[test]
fn a_move_whose_text_the_workspace_already_holds_is_refused() {
    mc_dreamer::dreamer::tasks::lift_workspace::tests::a_move_whose_text_the_workspace_already_holds_is_refused(
        crate::app_read::dreamer_tests::assert_run_dropped_kinds,
    );
}
