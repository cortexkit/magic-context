# Why a chat's summaries wait: a spending limit

What Magic Context answers about a chat whose summaries wait because of a
spending limit the person set. It adds a value to the member `on` of the row
`summarizer`, which apps read with `session_data.read`, section `summarizer`:

```json
{"state": "waiting", "on": "spend_limit", "until_ms": 1800032400000}
```

- **What an app may say:** without a `cause`, that the spending limit is
  reached. With `"cause": {"code": "totals_unsynced"}` only "couldn't check the
  spending limit", never "limit reached": what the person's other computers
  spent could not be read, so the limit may have room. That cause also has
  `causes`, the same as a code of the `cortexkit-causes` contract:
  `[{"code": "summary_totals_missing", "group": "connection"}]`.
- **`until_ms`** is when the limit starts anew. With the cause
  `totals_unsynced` it is the next try, five minutes after the last one. When
  the runner names no time for the limit, it is the next hourly try.
- **Before `until_ms`** Magic Context tries again every hour, because the
  person can raise the limit at any time. "Summarize history" tries at once.
  The row is `running` during a try, and `waiting` again if the limit still
  holds.
- **An app that doesn't know `spend_limit`** shows a plain wait, as for any
  other unknown value of `on`. Everything else in the row is as for
  `on: "account"`.

| File | What it shows |
| --- | --- |
| [`reached.session-data.reply.json`](reached.session-data.reply.json) | The limit is reached and starts anew in nine hours. |
| [`totals-unsynced.session-data.reply.json`](totals-unsynced.session-data.reply.json) | The limit couldn't be checked. |
| [`no-reset.session-data.reply.json`](no-reset.session-data.reply.json) | The limit is reached, and the runner named no time for it. |

`SHA256SUMS` pins the files. To record them again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::summarizer::spend_limit_tests::samples
```
