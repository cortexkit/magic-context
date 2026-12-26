# thalamus-import-samples-v2.4

What changed from [v2.3](../thalamus-import-samples-v2.3/): a chat whose imported copy was
deleted can be imported again. The operations and their requests are the same as before.

One Pi chat is imported into Thalamus, started and adopted, released by its owner,
and then imported again from the unchanged source. The regression runs the import
and session-release handlers with test stores and a stand-in host. The
`session.release` request is bound to the first reply's session route.

| Files | What they show |
|---|---|
| `first-install.*.json` | The first import keeps the source's original destination identity. |
| `release.*.json` | The imported chat is deleted. This does not change the source journal. |
| `second-install.*.json` | A fresh key imports the same source under a different destination identity. The list still describes the same numbered history. |

Agent Coordination and Magic Context take `session_id_new` and `session_ref_new`
from each install reply. `native_session` is the source identifier; it does not
change. A replay of the first request key still answers for the first import.

To verify the published files:

```sh
cargo test --locked -p thalamus-harness-module --features test-support --lib import_install_pi_takes_a_deleted_chat_again_and_keeps_none_of_its_text
(cd crates/thalamus-harness-module/test-vectors/thalamus-import-samples-v2.4 && sha256sum -c SHA256SUMS)
```
