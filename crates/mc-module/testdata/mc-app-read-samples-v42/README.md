# mc-app-read-samples-v42

`context.search` finds messages of one chat by words. This set records its
replies and refusals, also as a phone gets them.

## Request

`{"query": "…", "scope": {"session": {"runner": "…", "harness": "…", "session": "…"}}, "sources": ["message"], "cursor": "…"}`

- `query` has 1 to 4,096 bytes and no NUL.
- `scope.session` needs all three members. Take it unchanged from the chat's
  entry in the chat list. Without `runner` the read is refused with
  `invalid_params`.
- `sources` can be left out. The only value it takes is `["message"]`.
- `cursor` is left out for the first page, and is the previous reply's
  `next_cursor` after that.

A phone sends the same request over its route through Connected Devices, and
gets the same reply.

## Reply

- **What is searched:** what the person and the agent wrote. Tool output and
  reasoning are not.
- **`snippet`** is plain text of at most 222 UTF-16 units. A longer message is
  cut around the match, with `…` at each cut end. Line breaks are spaces, but
  Markdown characters stay, so don't draw it as Markdown.
- **`match_ranges`** are `[start, end)` pairs of **UTF-8 byte** offsets into
  `snippet`. Kotlin, Java, Swift and JavaScript count otherwise: cut the UTF-8
  bytes and decode them. `search-markdown.json` has letters and a symbol of
  several bytes before the match, so that a wrong count shows.
- **Order:** best match first, at most 50 on a page. `next_cursor` is `null` on
  the last page.
- **`at_ms`** is `null` when the time of a message isn't known.

## Refusals

| Code | What an app does |
| --- | --- |
| `store_unavailable`, `deadline_exceeded` | Try the same request again after a moment. `deadline_exceeded` comes from the way to a phone, not from Magic Context. |
| `cursor_invalid` | The chat or its summaries changed. Search again without `cursor`. |
| `session_not_found` | This computer has no such chat. |
| `session_runner_mismatch`, `session_ambiguous` | Read the chat list again and take the reference from there. |
| `invalid_params` | A fault of the request. `detail.field` names the member. |
| `app_op_unavailable` | This version of Magic Context has no search. Versions before this set also answered it for a read that failed for a moment. |

## Files

| File | Request and reply |
| --- | --- |
| [`search-hits.json`](search-hits.json) | Three matches, of the person and of the agent. One has no time. |
| [`search-markdown.json`](search-markdown.json) | A match in a message with a list, bold text and code. |
| [`search-page-1.json`](search-page-1.json) | The first 50 of 57 matches. |
| [`search-page-2.json`](search-page-2.json) | The other 7. |
| [`search-empty.json`](search-empty.json) | Nothing found. |
| [`search-cursor-invalid.json`](search-cursor-invalid.json) | A cursor from an older version. |
| [`search-session-not-found.json`](search-session-not-found.json) | An unknown chat. |
| [`search-runner-missing.json`](search-runner-missing.json) | A chat reference without `runner`. |
| [`search-store-unavailable.json`](search-store-unavailable.json) | The database isn't open at this moment. |
| [`search-query-invalid.json`](search-query-invalid.json) | An empty `query`. |
| [`fed-phone-search-hits.json`](fed-phone-search-hits.json) | `search-hits.json` as a phone gets it. |
| [`fed-phone-search-cursor-invalid.json`](fed-phone-search-cursor-invalid.json) | `search-cursor-invalid.json` as a phone gets it. |
| [`fed-phone-search-session-not-found.json`](fed-phone-search-session-not-found.json) | `search-session-not-found.json` as a phone gets it. |

All [v41](../mc-app-read-samples-v41/README.md) JSON samples are carried forward
byte for byte. `SHA256SUMS` pins the complete set in filename order.

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::search_tests::samples_v42 -- --exact
```
