# Local AI Engine rerank budget: live replies (5 Dec 2026, build 6d8ee77f)

These replies were recorded from the live module with `subc_call` on lane `gte-reranker-modernbert-base-metal`.

- `rerank-score-ok.json`: a successful call. `real_token_counts` is `[query, candidate_1, …, candidate_n]`: one entry for the query, then one per candidate. These are each text's own tokens, without special tokens or template. It's always present on a scored reply.
- `rerank-score-request-too-large-tokens.json`: over the token budget. `details` holds the totals only, `{candidates, max_candidates, max_tokens, tokens}`. `tokens` is the exact number compared against `max_tokens`.
- `rerank-score-request-too-large-candidates.json`: over the candidate cap. `tokens` is absent, because nothing was tokenized.
- `models-list-reranker-row.json`: the lane's row from `models.list`. The budget is at `result.models[i].inline_budget` = `{max_items, max_tokens}`, where `models[i].model_id` is the lane id.

How the total is counted on this lane, measured: each candidate contributes query tokens + candidate tokens + 3. One candidate of 2,701 tokens with a 6-token query gives `real_token_counts [6, 2701]`. Four of them were refused with `tokens: 10840`, which is 4 × (6 + 2701 + 3). So, from a scored reply's `real_token_counts`, the total for that call is the sum over i of (q + c_i + 3). Other catalog rerankers use their own template, so the per-pair overhead differs there. The wire contract describes catalog lanes as counting the composed pair, template included.
