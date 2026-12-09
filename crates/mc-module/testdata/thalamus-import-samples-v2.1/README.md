# thalamus-import-samples-v2.1

This synthetic OpenCode 2 chat supersedes v2 for the sealed list row shape.
Every kept part has an `edit_id` and `digest` from its compaction entry. Use
`edit_id`, not the list's `part` key, for a compaction view's Drop or Replace.

- `msg_sample_error` has a non-null message `error` despite its `finish: "stop"`.
  Both kept parts have `null` draft positions and `:stored:` part keys. A missing
  or null `finish` also marks a cut reply, as does a legacy reasoning item with
  a `time` object but no completed time.
- `msg_sample_stored` is a finished reply with `source_parts: [null, 0]`. The
  next assistant reply uses a different model, so the draft drops the empty
  signed reasoning. The list still names it `msg_sample_stored:stored:0`.
- Ordinary rows such as `msg_sample_user` and `msg_sample_reply` omit
  `source_parts` because the stored and draft positions already agree.

`install.request.json` shows the wire body. `install.reply.json` and the exact
sealed `list.json` came from the production install function via the test rig,
not the dispatch wrapper. The rig uses a disposable source database and a
stand-in destination. The `list-page` pair uses the management dispatcher;
its reply carries those same sealed bytes, without a `result` envelope.

To record the JSON again from the repository root:

```sh
THALAMUS_TEST_IMPORT_SAMPLES_V2_1_DIR="$PWD/samples-v2.1" \
  cargo test --locked -p thalamus-harness-module --features test-support \
  --lib runner::import::tests_samples::import_record_samples_v2_1 -- --exact
```

Verify the recorded bytes from this directory with `sha256sum -c SHA256SUMS`.
