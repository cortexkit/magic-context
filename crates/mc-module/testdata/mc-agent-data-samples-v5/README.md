# mc-agent-data-samples-v5

Compared with [v4](../mc-agent-data-samples-v4/README.md), the move snapshots now record `context.db/125` instead of `context.db/123`, changing their digests and the corresponding version-mismatch refusal but not the carried rows. The [schema 124 prepare reply](../harness-change-move-125/source-prepare-at-124.json) checks that the compatible older payload still installs.

The v4 README describes the same scenario, message names, refusal and reply
envelopes, and recorder procedure. Each of the `service-`, `source-`,
`receiver-` and `wire-` producers verifies the files with its prefix using
the `cortexkit-role-agent-data` types. `SHA256SUMS` covers every other file in
this directory.
