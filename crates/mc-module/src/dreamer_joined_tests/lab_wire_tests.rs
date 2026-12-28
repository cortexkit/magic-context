#[tokio::test]
async fn scripted_lab_records_verdicts_and_request_with_only_attribution_in_the_live_store() {
    mc_dreamer::dreamer::lab::tests::scripted_lab_records_verdicts_and_request_with_only_attribution_in_the_live_store(super::with_transport).await;
}

#[tokio::test]
async fn a_lab_session_runs_without_our_step_and_output_limits() {
    mc_dreamer::dreamer::lab::tests::a_lab_session_runs_without_our_step_and_output_limits(
        super::with_transport,
    )
    .await;
}

#[tokio::test]
async fn lab_single_checkout_is_the_read_and_git_root_without_a_folder_hint() {
    mc_dreamer::dreamer::lab::tests::lab_single_checkout_is_the_read_and_git_root_without_a_folder_hint(super::with_transport).await;
}

#[tokio::test]
async fn incomplete_lab_keeps_accepted_calls_and_lists_missing_ids() {
    mc_dreamer::dreamer::lab::tests::incomplete_lab_keeps_accepted_calls_and_lists_missing_ids(
        super::with_transport,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn lab_restart_resumes_same_run_and_completes_verdicts() {
    mc_dreamer::dreamer::lab::tests::lab_restart_resumes_same_run_and_completes_verdicts(
        super::with_transport,
    )
    .await;
}

#[tokio::test]
async fn history_omits_sessions_mapped_to_multiple_harnesses_in_the_same_project() {
    mc_dreamer::dreamer::lab::tests::history_omits_sessions_mapped_to_multiple_harnesses_in_the_same_project(super::with_transport).await;
}

#[tokio::test]
async fn lab_review_account_limit_after_submit_never_starts_a_second_child() {
    mc_dreamer::dreamer::lab::tests::lab_review_account_limit_after_submit_never_starts_a_second_child(super::with_transport).await;
}

#[tokio::test]
async fn lab_review_complete_verdicts_remain_complete_at_step_cap() {
    mc_dreamer::dreamer::lab::tests::lab_review_complete_verdicts_remain_complete_at_step_cap(
        super::with_transport,
    )
    .await;
}

#[tokio::test]
async fn lab_review_merge_requires_an_active_project_destination_outside_or_inside_sample() {
    mc_dreamer::dreamer::lab::tests::lab_review_merge_requires_an_active_project_destination_outside_or_inside_sample(super::with_transport).await;
}

#[tokio::test]
async fn lab_review_submit_saves_valid_verdicts_and_accepts_only_the_retry() {
    mc_dreamer::dreamer::lab::tests::lab_review_submit_saves_valid_verdicts_and_accepts_only_the_retry(super::with_transport).await;
}

#[tokio::test]
async fn submit_names_only_accepted_replacements_and_keeps_guards() {
    mc_dreamer::dreamer::lab::tests::submit_names_only_accepted_replacements_and_keeps_guards(
        super::with_transport,
    )
    .await;
}

#[tokio::test]
async fn lab_review_invalid_submit_changes_no_entries_on_disk() {
    mc_dreamer::dreamer::lab::tests::lab_review_invalid_submit_changes_no_entries_on_disk(
        super::with_transport,
    )
    .await;
}
#[tokio::test]
async fn frozen_memory_search_keeps_the_operators_unchecked_pack_rows() {
    let constructor = concat!("::from_frozen_", "memory_copy(");
    let callers: Vec<_> = crate::embedded_text_tests::shipped_rust_sources()
        .into_iter()
        .filter_map(|(name, path)| {
            let count = crate::embedded_text_tests::production_source(
                &crate::embedded_text_tests::source_text(&path),
            )
            .matches(constructor)
            .count();
            (count > 0).then_some((name, count))
        })
        .collect();
    assert_eq!(
        callers,
        [
            ("dreamer/lab/mod.rs".to_owned(), 1),
            ("dreamer/lab/second_look.rs".to_owned(), 1),
        ]
    );
    mc_dreamer::dreamer::lab::tests::frozen_memory_search_keeps_the_operators_unchecked_pack_rows()
        .await;
}
