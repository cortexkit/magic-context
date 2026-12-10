# mc-app-read-samples-v39

`memories.page` and `memories.get` still list and return memories of packs
that are not installed. A row whose category namespace names a pack this
process has not checked adds `hidden_from_agents: "pack_not_installed"`.
The field is absent for checked packs, module categories (`mc:`), and legacy
categories without a namespace. It is not a sensitivity flag: `sensitive`
continues to be reported separately.

| File | Request and reply |
| --- | --- |
| [`memories-page-pack-not-installed.json`](memories-page-pack-not-installed.json) | A page lists the memory and the reason it is hidden from agents. |
| [`memories-get-pack-not-installed.json`](memories-get-pack-not-installed.json) | Fetching the same memory by id returns its content and the reason. |

All [v38](../mc-app-read-samples-v38/README.md) JSON samples are carried forward
byte for byte. `SHA256SUMS` pins the complete set in filename order.

```sh
MC_REGENERATE_APP_READ_SAMPLES=1 cargo test --locked -p mc-module --lib app_read::tests::samples_v39_memory_visibility -- --exact
```
