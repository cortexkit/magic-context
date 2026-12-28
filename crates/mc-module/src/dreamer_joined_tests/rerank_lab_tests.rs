#[tokio::test]
async fn budget_refused_lab_searches_return_words_without_a_paid_rerank() {
    use crate::embedding::circuit_tests::Endpoint;
    use crate::ports_joined_tests::spend::verdicts::{tracker, Answer, REFUSE, REFUSE_OVERALL};

    let endpoint = Endpoint::hanging().await;
    let reporter = crate::spend::Reporter::default();
    let verdicts = tracker(
        &reporter,
        [
            Answer::Reply(REFUSE),
            Answer::Reply(REFUSE_OVERALL),
            Answer::Reply(REFUSE_OVERALL),
        ],
    );
    let (embedding, rerank) =
        crate::ports_joined_tests::spend::configured(&endpoint, &reporter, true).await;
    mc_dreamer::dreamer::lab::tests::rerank_lab::budget_refused_lab_searches_return_words_without_a_paid_rerank(
        &endpoint, verdicts, embedding, rerank,
    ).await;
}
