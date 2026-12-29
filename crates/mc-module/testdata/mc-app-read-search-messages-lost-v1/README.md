# A search that can't reach some old messages of its chat

What `context.search` answers when a stored part of the chat can't be opened any
more, for example because its file is damaged. The messages in that part can't be
searched. Everything else is searched as usual, so this is an ordinary answer:

```json
"complete": false,
"cause": {
  "code": "messages_lost",
  "message": "Some older messages in this chat can't be searched because their saved copy can't be read.",
  "causes": [{"code": "messages_lost", "group": "disk"}]
}
```

- **`complete`** is `false` exactly when `cause` is there. Until this version it
  was always `true`.
- **`cause`** has the form that the row `summarizer` has: an app that reads
  `causes` shows it in the person's language, any other app can show `message`.
- **It lasts.** It isn't "not yet", and searching again doesn't help. It goes
  away only when the part can be read again, which Magic Context tries at each
  start of the chat.
- `hits`, `next_cursor` and the paging are the same as without it. Each page
  has the `cause`. A `next_cursor` comes only with a full page of 50 hits, so
  never without hits.

| File | What it shows |
| --- | --- |
| [`hits.json`](hits.json) | One hit, and older messages that couldn't be searched. |
| [`page-1.json`](page-1.json), [`page-2.json`](page-2.json) | 51 hits on two pages, each with the `cause`. |
| [`no-hits.json`](no-hits.json) | Nothing found. "No results" alone would claim too much. |

`SHA256SUMS` pins the files. To record them again:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib search_marks_a_page_incomplete
```
