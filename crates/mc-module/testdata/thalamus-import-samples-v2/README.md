# thalamus-import-samples-v2

These examples follow a synthetic Pi chat through Thalamus's import handlers.
`install.reply.json` names and hashes the exact bytes in `list.json`;
`list-page.reply.json` carries those same bytes. Source discovery substitutes an
example path for the disposable test directory. `refusals.json` shows several
refusals emitted by the handlers; readers should match codes and structured
details rather than messages.

Each sealed message row describes the neutral entry's parts in order.
`numbers[].part` indexes that array. `source_parts` maps kept parts back to the
source row's positions when the import left parts out. Pi tool results fold into
their earlier tool call and have no kept parts of their own.

To record the examples again from the repository root, give the test a new
private Pi source directory and a sample output directory:

```sh
scratch=$(mktemp -d)
PI_CODING_AGENT_DIR="$scratch/pi" THALAMUS_TEST_IMPORT_SAMPLES_DIR="$PWD/samples-v2" \
  cargo test --locked -p thalamus-harness-module --features test-support \
  --lib runner::import::tests_samples::import_record_samples_v2 -- --exact
rm -rf "$scratch"
```

From this directory, verify the recorded bytes with `sha256sum -c SHA256SUMS`.
