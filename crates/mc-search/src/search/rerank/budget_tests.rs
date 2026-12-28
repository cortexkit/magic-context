use super::test_support::{lane, marked};
use super::*;

const METAL: &str = "gte-reranker-modernbert-base-metal";

#[test]
fn generated_prefixes_are_maximal_with_query_bytes_counted_for_every_pair() {
    let mut random = 0x665c_a5f2_u64;
    let mut sample = |modulus| {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((random >> 32) as usize) % modulus
    };
    let mut forced_one = 0;
    for _ in 0..1000 {
        let query = "é".repeat(1 + sample(129));
        let docs: Vec<_> = (0..1 + sample(20))
            .map(|_| "字".repeat(1 + sample(341)))
            .collect();
        let byte_count =
            |n| docs.iter().take(n).map(|doc| doc.len()).sum::<usize>() + n * query.len();
        let max_tokens = 1 + sample(10000);
        let tokens = max_tokens + 1 + sample(12000);
        let bound = byte_count(docs.len()) * max_tokens * 9 / (tokens * 10);
        let kept = prefix_for_tokens(&query, &docs, tokens as u64, max_tokens as u64);
        assert!((1..=docs.len()).contains(&kept));
        if byte_count(1) > bound {
            forced_one += 1;
            assert_eq!(kept, 1);
        } else {
            assert!(byte_count(kept) <= bound, "kept {kept}, bound {bound}");
        }
        if kept < docs.len() {
            assert!(byte_count(kept + 1) > bound, "kept {kept}, bound {bound}");
        }
    }
    assert!(forced_one > 0);
}

#[test]
fn the_cut_uses_the_bytes_of_the_refused_call_and_never_resends_it_unchanged() {
    let query = "q";
    let docs = [
        "a".repeat(51),
        "b".repeat(10),
        "c".repeat(40),
        "d".repeat(10),
    ];
    let budget = InlineBudget {
        max_items: 64,
        max_tokens: 8192,
    };
    let both = SizeRefusal::from_details(
        &json!({"candidates": 4, "max_candidates": 2, "tokens": 100, "max_tokens": 70}),
    );
    assert_eq!(both.cut(query, &docs, &budget).unwrap().kept, 2);
    let one = SizeRefusal::from_details(
        &json!({"candidates": 1, "max_candidates": 64, "tokens": 100, "max_tokens": 70}),
    );
    assert!(one.cut(query, &docs[..1], &budget).is_none());
    let no_details = SizeRefusal::from_details(&json!({}));
    assert!(no_details.cut(query, &docs, &budget).is_none());
    let incomplete = SizeRefusal::from_details(&json!({
        "candidates": 2, "max_candidates": 2, "max_tokens": 70
    }));
    assert!(incomplete.cut(query, &docs, &budget).is_none());
}

#[test]
fn recorded_synapse_replies_decode_and_exercise_both_size_cuts() {
    const LIST: &str = include_str!(
        "../../../../mc-module/testdata/synapse-rerank-budget-1205/models-list-reranker-row.json"
    );
    const SCORED: &str = include_str!(
        "../../../../mc-module/testdata/synapse-rerank-budget-1205/rerank-score-ok.json"
    );
    const COUNT: &str = include_str!("../../../../mc-module/testdata/synapse-rerank-budget-1205/rerank-score-request-too-large-candidates.json");
    const TOKENS: &str = include_str!(
        "../../../../mc-module/testdata/synapse-rerank-budget-1205/rerank-score-request-too-large-tokens.json"
    );
    let parse = |sample| serde_json::from_str::<Value>(sample).unwrap();
    let mut listing = parse(LIST);
    let scored = parse(SCORED);
    // The sample is a row extract. A full listing supplies the table epoch
    // at the result level, which must agree with the recorded score reply.
    assert_eq!(
        pin(listing.clone()),
        Err(Skipped("catalog_validation".into()))
    );
    listing["result"]["table_epoch"] = scored["result"]["table_epoch"].clone();
    listing["result"]["models"][0]["default_for_task"] = json!("rerank");
    let pinned = pin(listing).unwrap().unwrap();
    assert_eq!(pinned.lane, METAL);
    assert_eq!(
        pinned.inline_budget,
        InlineBudget {
            max_items: 64,
            max_tokens: 8192
        }
    );
    assert_eq!(
        scores(scored, &pinned, 2).unwrap(),
        [0.8870594501495361, 0.06272745132446289]
    );
    for (sample, count, kept, tokens) in [(COUNT, 65, 64, None), (TOKENS, 5, 3, Some(10050))] {
        let refused = scores(parse(sample), &pinned, count).unwrap_err();
        assert_eq!(refused.skip, Skipped("request_too_large".into()));
        let cut = refused
            .size
            .unwrap()
            .cut(
                "sample query",
                &vec!["sample document".into(); count],
                &pinned.inline_budget,
            )
            .unwrap();
        assert_eq!((cut.kept, cut.tokens, cut.max_tokens), (kept, tokens, 8192));
    }
    let older =
        pin(json!({"result":{"table_epoch":1,"models":[marked(lane(METAL, "enabled", 'a'))]}}))
            .unwrap()
            .unwrap();
    assert_eq!(older.inline_budget, pinned.inline_budget);
}
