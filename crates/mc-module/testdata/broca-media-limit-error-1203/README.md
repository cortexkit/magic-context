# broca run error on a media limit (attachment limits, broca 0.4.181)

Recorded by broca's own test rig from a stub provider; no real session.

- `before.json`: the run's `error` object today, when a provider refuses a request as too large
  (Anthropic 413). Ordinary sessions keep exactly these bytes after 0.4.181.
- `after.json`: the same refusal in a session whose compaction provider declares
  `compaction-media-limits/v1`, when broca's one smaller retry can't remove anything. The run
  ends `state: "error"` with this object as `error` in `run.status`, `run.result` and the
  `run_finished` event.

New members against `before.json`: `provider_code` is `media_limit_exceeded`;
`detail: {"limit": ...}` is the contract's open detail (llm-runner 0.10.12,
`RunError::media_limit_detail()`); `provider` names the provider; `provider_detail_code` keeps
the provider's own code. `class` stays `permanent`, and `message` and `status` are unchanged.
