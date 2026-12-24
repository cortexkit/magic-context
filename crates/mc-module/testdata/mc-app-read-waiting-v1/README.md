# A chat that waits for its next message

What Magic Context answers about a chat that was imported from 0.49 or moved to
another harness, and has had no message since. Its summaries, memories and
search work. Its token breakdown, its meta data and the reasons for cache
rewrites start with the next message, however long that takes.

The error has the code apps already know from a chat that is still being
loaded, `store_unavailable`, and now a reason beside it:

```json
{"code": "store_unavailable", "detail": {"reason": "waits_for_next_message"}}
```

- **With this reason:** nothing is loading. Say that Magic Context starts with
  the next message, and don't read again until the chat has one.
- **Without a reason, or with one you don't know:** as before. The answer can be
  there in a moment.

| File | The read |
| --- | --- |
| [`meta-waits.json`](meta-waits.json) | `session_data.read` with `section: "meta"` |
| [`token-breakdown-waits.json`](token-breakdown-waits.json) | `session_data.read` with `section: "token_breakdown"` |
| [`cache-why-waits.json`](cache-why-waits.json) | `context.cache_why` |

`SHA256SUMS` pins the answers. To record them again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::lazy_tests::reads_of_a_chat
```
