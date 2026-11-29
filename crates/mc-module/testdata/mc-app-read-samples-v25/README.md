# mc-app-read-samples-v25

`memories.stats` adds `memory_sharing`, which describes the computer, not
the project, workspace or personal owner named in the request. The five new
replies show `on` (no `reason`), `off` (`disabled` or `not_set_up`), and
`waiting` (`unreachable` or `moving`). The rest of each reply is unchanged.

Both words are open, so a later module may add a `state` or a `reason`.
A reader treats an unknown `state` as "waiting", and an unknown `reason`
under a known state keeps that state's meaning with no specific cause.
`waiting_changes` is always present and is 0 when nothing waits.

All [v24](../mc-app-read-samples-v24/README.md) JSON samples are copied
byte-for-byte. To regenerate the v25 samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v25 -- --exact
```
