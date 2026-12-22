# mc-app-read-samples-v40

When a nightly task is skipped, `dreamer.status` returns the person-facing
sentence as both `last.reason` and `last.error`. A skipped row recorded before
this change still returns its original diagnostic in `last.error` alone.

| File | Request and reply |
| --- | --- |
| [`dreamer-status-skipped.json`](dreamer-status-skipped.json) | One project lists a newly skipped task with both fields and an older skip with only `error`. |

All [v39](../mc-app-read-samples-v39/README.md) JSON samples are carried forward
byte for byte. `SHA256SUMS` pins the complete set in filename order.

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::dreamer_tests::samples_v40_skip_reasons -- --exact
```
