# mc-flow-read-scope-v1

Two `events_get` exchanges for the Basal flow module and the CKDESK desktop
app, recorded from Magic Context's management handler with a sealed
`memory_keeper_list` v1 on a fixture store.
The request is identical in both files. The `bind` object records the caller
and scope attested by the daemon, not fields the caller sends in `params`.

- `events-get-admitted.json`: the stamped agent is `docs-agent`, the project's
  only live head. The reply carries the stored JSON string, its SHA-256, the
  event name and key, and the publication state. `pending` means the fixture
  sealed the list but did not send its notice.
- `events-get-refused.json`: the stamped agent is `other-alfonso`. The error
  frame is identical to one for an unknown key. Missing agent stamps and
  projects without a unique head are refused the same way.

Magic Context checks the current head of the stored event's project, not the
head that held the project at sealing, publication, or route bind. The same
check applies to documentation proposal bodies and states; a proposal key
with an old project alias is checked against the joined project.

`SHA256SUMS` covers the two JSON samples. From the repository root, regenerate
them with:

```sh
MC_FLOW_READ_SCOPE_OUT="$PWD/crates/mc-module/testdata/mc-flow-read-scope-v1" \
  cargo test -p mc-module --lib --locked transport::flow_tests::keeper_flow_read_wire_samples_are_current -- --exact
```
