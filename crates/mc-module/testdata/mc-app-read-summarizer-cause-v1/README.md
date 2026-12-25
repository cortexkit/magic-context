# Why a chat's summaries wait: no model

What Magic Context answers about a chat whose summary can't run because AI
Model Routing has no model for it. Often a setting is all it takes. For
example, the person's only key is pay-per-use, and the settings keep such keys
out of background work.

The row `summarizer` then has the member `cause`. Apps read the row with
`session_data.read`, section `summarizer`:

```json
"cause": {
  "code": "no_model",
  "message": "The pay-per-use key for \"example-provider\" could take this job, ..."
}
```

- **`code`** is `no_model`. Other codes may follow; treat one you don't know as
  if there were no `cause`.
- **`message`** is the sentence AI Model Routing gave for the person. It is one
  line of at most 300 characters; a longer one is cut and ends in "…". It is
  missing when Routing gave none.

**When it is there:** the state is `paused` or `waiting`, and the newest try
ended because Routing had no model for the summary. It doesn't matter whether
the summary started by itself, with "Summarize history", or as a retry. A chat
that isn't loaded keeps the `cause` while it is `paused` because of it.

**When it isn't there:**

- The state is `idle` or `running`.
- The chat waits for an account or for a person; `on` says so.
- Every account is busy for the moment, or Routing is still starting.
- The try failed for another reason, for example an answer that couldn't be
  used, or Routing couldn't be reached.

It goes away when a later run gets a model, when the chat no longer has a
summarizer, and when the pause or the wait ends. A new refusal replaces it.

`context.watch` sends an update when the `cause` appears, changes or goes away.
The update only names the chat, as every other update does: read the row again
to see the `cause`.

| File | What it shows |
| --- | --- |
| [`paused.session-data.reply.json`](paused.session-data.reply.json) | "Summarize history" had no model; `until_ms` is its next try. |
| [`waiting.session-data.reply.json`](waiting.session-data.reply.json) | Routing had no model and named the time to ask again. |
| [`cleared.session-data.reply.json`](cleared.session-data.reply.json) | A later run got a model and its summaries are stored. |
| [`changed.watch.update.json`](changed.watch.update.json) | The `context.watch` update after only the `cause` changed. |

`SHA256SUMS` pins the files. To record them again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::summarizer::cause_tests::samples
```
