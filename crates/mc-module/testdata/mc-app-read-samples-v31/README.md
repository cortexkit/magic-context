# mc-app-read-samples-v31

`notes.page` optionally takes a `session` object. When supplied, it must
include `runner`, `harness`, and `session`. The v31 set adds two examples
to [v30](../mc-app-read-samples-v30/README.md):

| File | Request and reply |
| --- | --- |
| [`notes-page-session.json`](notes-page-session.json) | Lists active session notes for one session in a project. |
| [`notes-page-session-without-runner.json`](notes-page-session-without-runner.json) | The same request without `session.runner` returns `invalid_params` with `detail.field: "runner"`. |

All v30 JSON samples are copied byte for byte. `SHA256SUMS` pins the
complete set in filename order.

To regenerate the samples and sorted `SHA256SUMS`:

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v31 -- --exact
```
