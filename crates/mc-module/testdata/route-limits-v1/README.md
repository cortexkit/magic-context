# Resolved model limits (`routing/v1`)

These are request and reply bodies captured from Striatum's real routing
handlers. Identities, catalog pages, credentials and clock are synthetic.

| Sample | What the reply shows |
| --- | --- |
| `api-key-catalog` | With no rules, API-key admission for GPT-6.2 Sol gets both limits from the catalog: 1,050,000 context and 128,000 output. |
| `chatgpt-placeholder` | A separate ChatGPT admission for the same model gets the plane's 500,000 context. In this sample's synthetic catalog, the output limit equals that window, which marks it as a placeholder, so the reply gives the 32,000 fallback. A real output limit below the window is used as served. |
| `continue-oauth` | The failed OAuth credential is replaced by another OAuth credential. The offer still includes both limits. Both accounts use the same catalog plane, so the limits do not change. Continuation does not change auth methods. |
| `project-rule` | The daemon-stamped project supplies the model/workload context cap; the reply names the project layer and the bound selection's consumer. |
| `alfonso-rule` | A rule under `model_limits.alfonsos` for the agent the daemon attributes the call to wins over the user setting for the same model. |
| `select` | The two top-level token fields equal the resolved numbers, with the computer rule named as their source. |

Run the drift test with:

```sh
cargo nextest run --locked -p striatum-module --bin ck-striatum -E 'test(resolved_limits_handler_samples_regenerate_byte_for_byte)'
```

Set `UPDATE_ROUTE_LIMITS_VECTORS=1` on that command to record the handler
bodies and refresh `SHA256SUMS`. Verify the recordings independently with
`(cd test-vectors/route-limits-v1 && shasum -a 256 -c SHA256SUMS)`.
