# Why a chat's summaries wait or pause: `cause`

What Magic Context answers about a chat whose summary can't run because AI
Model Routing has no model for it, or has stopped because the request's
earlier spending approval no longer covers it. For `no_model`, a setting is
often all it takes. For example, the person's only key is pay-per-use, and
the settings keep such keys out of background work.

The row `summarizer` then has the member `cause`. Apps read the row with
`session_data.read`, section `summarizer`:

```json
"cause": {
  "code": "no_model",
  "message": "The pay-per-use key for \"example-provider\" could take this job, ...",
  "causes": [
    {"code": "summary_without_model", "group": "other"},
    {"code": "paid_use_not_allowed", "group": "permission", "module": "striatum",
     "values": {"provider": {"id": "example-provider"}}}
  ]
}
```

- **`code`** is `no_model` or `spending_placement_changed`. Other codes may
  follow; an app that doesn't know a code shows `message`.
- **`message`** is the sentence to show the person. With `no_model` it is the
  one line AI Model Routing gave (at most 300 characters, cut with "…" if
  longer; missing when Routing gave none). With `spending_placement_changed`
  it is always "The earlier spending approval no longer covers this summary.
  The next one asks for the current cost." (or the same sentence about "this
  task" on a nightly task's run record).
- **`causes`** says the same as codes, in the form of the `cortexkit-causes`
  contract, so that an app can show it in the person's language. An app that
  reads it shows it instead of `message`. The first entry is Magic Context's
  own. With `no_model`, AI Model Routing's reasons follow it when Routing sent
  any: each has the `module` whose list explains the code. There are 1 to 8
  entries. Versions before this one send no `causes`, and a pause that was
  saved by one has the first entry alone.

**When it is there:**

- With `no_model`: the state is `paused` or `waiting`, and the newest try ended
  because Routing had no model for the summary. It doesn't matter whether the
  summary started by itself, with "Summarize history", or as a retry. A chat
  that isn't loaded keeps the `cause` while it is `paused` because of it.
- With `spending_placement_changed`: the runner refused the request with
  `account_selection_final` and `cause: spending_placement_changed` (its
  earlier spending approval no longer covers it, for example after another
  key or a price change). The state is `paused` with `until_ms` ten minutes
  after the stop, and no `on`. Automatic summaries do not start before
  `until_ms`; after it, the next ordinary occasion starts a new request with
  a fresh spending check. A summary the person starts by hand ("Summarize
  history", `/ctx-wrapup`) starts at once with a new request instead of
  waiting for `until_ms`. The row also shows on a cold read from the store
  before the chat's worker is loaded.

**When `no_model` isn't there:**

- The state is `idle` or `running`.
- The chat waits for an account or for a person; `on` says so.
- Every account is busy for the moment, or Routing is still starting.
- The try failed for another reason, for example an answer that couldn't be
  used, or Routing couldn't be reached.

`no_model` goes away when a later run gets a model, when the chat no longer
has a summarizer, and when the pause or the wait ends. `spending_placement_changed`
goes away at `until_ms`, when a run starts, or when a person's manual start
clears the hold. A new refusal replaces it.

`context.watch` sends an update when the `cause` appears, changes or goes away.
The update only names the chat, as every other update does: read the row again
to see the `cause`.

| File | What it shows |
| --- | --- |
| [`paused.session-data.reply.json`](paused.session-data.reply.json) | "Summarize history" had no model; `until_ms` is its next try. |
| [`paused-without-reason.session-data.reply.json`](paused-without-reason.session-data.reply.json) | The same, but Routing gave its reason only as a sentence. |
| [`waiting.session-data.reply.json`](waiting.session-data.reply.json) | Routing had no model and named the time to ask again. |
| [`cleared.session-data.reply.json`](cleared.session-data.reply.json) | A later run got a model and its summaries are stored. |
| [`spending-placement-changed.session-data.reply.json`](spending-placement-changed.session-data.reply.json) | The summary stopped because its earlier spending approval no longer covers it; `until_ms` is ten minutes after the stop. |
| [`changed.watch.update.json`](changed.watch.update.json) | The `context.watch` update after only the `cause` changed. |

New against `mc-app-read-summarizer-cause-v2` are the member `causes` and the
file `paused-without-reason`. Everything else is the same.

`SHA256SUMS` pins the files. To record them again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::summarizer::cause_tests::samples
```
