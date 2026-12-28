#[tokio::test(start_paused = true)]
async fn permanent_send_ignores_retry_words() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::permanent_send_ignores_retry_words(
        crate::transport::send_refusal_from_wire_for_test,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_nightly_task_goes_on_with_the_next_model_when_one_cannot_be_used() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::a_nightly_task_goes_on_with_the_next_model_when_one_cannot_be_used(crate::transport::send_refusal_from_wire_for_test).await;
}

#[tokio::test(start_paused = true)]
async fn transient_send_with_plain_text_retries() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::transient_send_with_plain_text_retries(crate::transport::send_refusal_from_wire_for_test).await;
}

#[tokio::test(start_paused = true)]
async fn a_send_that_stays_transient_waits_instead_of_failing_the_model() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::a_send_that_stays_transient_waits_instead_of_failing_the_model(crate::transport::send_refusal_from_wire_for_test).await;
}

#[tokio::test(start_paused = true)]
async fn permanent_saved_head_authentication_is_not_retried() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::permanent_saved_head_authentication_is_not_retried(crate::transport::send_refusal_from_wire_for_test).await;
}

#[tokio::test(start_paused = true)]
async fn classless_or_unknown_send_does_not_retry_on_words() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::classless_or_unknown_send_does_not_retry_on_words(crate::transport::send_refusal_from_wire_for_test).await;
}

#[tokio::test(start_paused = true)]
async fn transient_send_code_keeps_backoff_for_a_short_hint() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::transient_send_code_keeps_backoff_for_a_short_hint(crate::transport::send_refusal_from_wire_for_test).await;
}

#[tokio::test(start_paused = true)]
async fn transient_send_honors_a_longer_hint() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::transient_send_honors_a_longer_hint(
        crate::transport::send_refusal_from_wire_for_test,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn transient_send_does_not_retry_above_thirty_seconds() {
    mc_dreamer::dreamer::run::tests::run_error_policy_tests::transient_send_does_not_retry_above_thirty_seconds(crate::transport::send_refusal_from_wire_for_test).await;
}
