#[tokio::test]
async fn a_due_run_maps_each_memory_in_a_child_of_its_own_through_the_engine() {
    mc_dreamer::dreamer::tasks::map_memories::tests::a_due_run_maps_each_memory_in_a_child_of_its_own_through_the_engine(
        crate::app_read::dreamer_tests::assert_stored_run_dropped_kinds,
    ).await;
}
