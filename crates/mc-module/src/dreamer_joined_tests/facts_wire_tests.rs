#[tokio::test]
async fn facts_run_reports_the_final_distinct_count() {
    mc_dreamer::dreamer::lab::tests::facts_tests::facts_run_reports_the_final_distinct_count(
        super::with_transport,
    )
    .await;
}
