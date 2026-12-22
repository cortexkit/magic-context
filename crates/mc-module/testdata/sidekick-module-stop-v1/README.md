# Sidekick requests owned by a module

Replies from `sidekick.module_requests` and `sidekick.module_stop` while serving real foreground Sidekick calls against the scripted Broca runner. The sampler substitutes a synthetic request ID, fixed timestamps, and a fixture model name for the runner's selected model. Other fields come from the handler.

`input_tokens`, `cached_input_tokens` and `cache_write_tokens` never overlap: add those that are present for everything the reader sent so far. A missing one is unknown, not zero. The scripted runner here reports no cache writes.

- `list.json`: the open request for the given caller session.
- `stop-one.json`: one reader stopped while its two siblings run.
- `stop-all.json` and `repeat-after-end.json`: the earlier answer survives both the stop and its replay.
- `wrong-module.json`, `unknown.json` and `expired.json`: the same non-disclosing `not_found` refusal.
- `fonso-refused.json`, `worker-refused.json`, `scoped-module-refused.json` and `app-refused.json`: ordinary permission refusals.
- `empty-tasks.json`, `repeated-task.json` and `out-of-range-task.json`: invalid selections.

To regenerate these samples from the repository root:

```sh
SIDEKICK_STOP_UPDATE_VECTORS=1 cargo nextest run --locked -p prefrontal-core-module --lib --bins -E 'test(/module_caller::stop::/)'
(cd test-vectors/sidekick-module-stop-v1 && shasum -a 256 *.json > SHA256SUMS)
```
