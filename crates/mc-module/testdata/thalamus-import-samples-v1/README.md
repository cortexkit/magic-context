# thalamus-import-samples-v1

Hand-written request and reply bodies for readers of Thalamus's import operations.
They describe the finished contract, not replies recorded from the current stubs.

The examples follow a Pi chat with two list rows. `list-sources.reply.json` also
shows skipped files and an unsupported journal. `install.reply.json` names the
exact bytes in `list.json`; `list-page.reply.json` carries those bytes in one page,
without a `result` envelope. All `import.*` success replies carry `result`.
`refusals.json` lists error bodies with the method that can return each one;
readers should match codes and structured details, not the human messages.

Check the pinned bytes with `sha256sum -c SHA256SUMS` from this directory.
