#[test]
fn keeper_merge_preserves_survivor_and_the_source_can_be_restored() {
    mc_dreamer::dreamer::tasks::keeper::finalize::tests::keeper_merge_preserves_survivor_and_the_source_can_be_restored(|conn, agent, input| crate::memory_tool::run(conn, agent, input).map(|_| ()));
}

#[test]
fn the_offered_restore_of_a_shared_memory_works_until_it_changes() {
    mc_dreamer::dreamer::tasks::keeper::finalize::tests::the_offered_restore_of_a_shared_memory_works_until_it_changes(|conn, agent, input| crate::memory_tool::run(conn, agent, input).map(|_| ()));
}

#[test]
fn real_agent_and_apps_undos_force_the_same_kind_to_proposal_without_protection() {
    mc_dreamer::dreamer::tasks::keeper::finalize::tests::real_agent_and_apps_undos_force_the_same_kind_to_proposal_without_protection(|conn, agent, input| crate::memory_tool::run(conn, agent, input).map(|_| ()));
}

#[test]
fn keeper_written_text_and_agent_text_restoration_are_not_rewritten_autonomously() {
    mc_dreamer::dreamer::tasks::keeper::finalize::tests::keeper_written_text_and_agent_text_restoration_are_not_rewritten_autonomously(|conn, agent, input| crate::memory_tool::run(conn, agent, input).map(|_| ()));
}
