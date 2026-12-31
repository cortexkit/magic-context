# mc-app-read-samples-v43

**Changed against [v42](../mc-app-read-samples-v42/README.md):** only the `title` and `description` of the two tasks in `dreamer-status.json`; they are now the ones in Settings, for example `Rate how important memories are` instead of `Classify memories`. No form changed.

A nightly task has one name in Settings, in `dreamer.status` and in the
commands that run it. Show `title` and `description` as they come and don't
match on them: the task's `kind` is the part that stays.

All other v42 JSON samples are carried forward byte for byte. `SHA256SUMS`
pins the complete set in filename order.

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::samples_v43_tests::samples_v43 -- --exact
```
