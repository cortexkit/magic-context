# run-media-limit-v1

Reader samples for a request refused before it reached the model. The runners
end each run in `error` with `provider_code: media_limit_exceeded` and name the
broken limit in `error.detail.limit`. The subscription event announces the end;
readers can then fetch the error with `run.status` or `run.result`.

| File | Body | Recording test |
| --- | --- | --- |
| `opencode2-run-status.json` | OpenCode 2 `run.status`, count limit | `opencode2::endpoint::tests::opencode2_media_step_refusal_ends_with_the_named_limit` |
| `opencode2-run-result.json` | OpenCode 2 `run.result` for the same run | `opencode2::endpoint::tests::opencode2_media_step_refusal_ends_with_the_named_limit` |
| `opencode2-run-finished.json` | OpenCode 2 `session.subscribe` control frame's `event` member | `opencode2::endpoint::tests::opencode2_media_step_refusal_ends_with_the_named_limit` |
| `pi-run-status.json` | Pi `run.status`, request-byte limit | `pi_head::open::tests::pi_media_step_refusal_ends_with_the_named_limit` |
| `pi-run-result.json` | Pi `run.result` for the same run | `pi_head::open::tests::pi_media_step_refusal_ends_with_the_named_limit` |
| `pi-run-finished.json` | Pi `session.subscribe` control frame's `event` member | `pi_head::open::tests::pi_media_step_refusal_ends_with_the_named_limit` |
| `claude-code-run-status.json` | Claude Code `run.status`, count-dependent long-edge limit | `runner::tests_claude_code::claude_gateway_media_step_refusal_ends_with_the_named_limit` |
| `claude-code-run-result.json` | Claude Code `run.result` for the same run | `runner::tests_claude_code::claude_gateway_media_step_refusal_ends_with_the_named_limit` |
| `claude-code-run-finished.json` | Claude Code `session.subscribe` control frame's `event` member | `runner::tests_claude_code::claude_gateway_media_step_refusal_ends_with_the_named_limit` |

Bodies are pretty-printed JSON. Fresh run IDs are replaced with a stable ID per
host so readers can match the event and result. As in `session-export-v1`, the
tests' scratch directories and checkout path are scrubbed as `/scratch` and
`/repo`. `SHA256SUMS` pins every file except itself.

To re-record, set `THALAMUS_RECORD_RUN_MEDIA_LIMIT_DIR` to an output directory
and run `cargo test --locked -p thalamus-harness-module --features test-support
--lib media_step_refusal_ends_with_the_named_limit` on the Linux builder. The
tests write the fresh bodies there and check their bytes against these files.
With the variable unset, the tests still compare but write nothing.
