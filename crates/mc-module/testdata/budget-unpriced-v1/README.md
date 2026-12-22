# Verdicts without an estimate (`budget-unpriced/v1`)

These are synthetic frame bodies for a spender that can't know the price of a
request and leaves `est_cost_nanos` out. The daemon supplies the spender
principal at route bind, outside the request params. The examples use a $5.00
daily limit for all spending. Hold and card IDs are fixed examples; callers use
the IDs from real replies.

| Sample | Meaning |
| --- | --- |
| `allow-with-hold.json` | The limit isn't reached, so the request is allowed with an open hold that reserves nothing. |
| `allow-repeat.json` | Asking again without an estimate returns the same hold and expiry. |
| `refuse-at-limit.json` | The limit is already reached and `at_limit` is `refuse`. |
| `pending-at-limit.json` | The limit is already reached and `at_limit` is `card`. The card isn't filed yet. |
| `card-filing.json` | The `consent.request` the Spending Tracker files for that card. It says the price isn't known instead of showing an amount. |
| `malformed-added-estimate.json` | The hold from `allow-with-hold.json` was placed without an estimate, so a repeat can't add one. |
| `malformed-null-estimate.json` | `null` isn't a missing estimate. |
| `malformed-max-cost.json` | `max_cost_nanos` needs an estimate. |
| `malformed-hold-id.json` | Only a request with an estimate can extend a hold. |
| `malformed-media.json` | A request with `media` details needs an estimate. |
| `status-unknown-cost.json` | `spend.limits.status` after that hold expired with no usage report. `unknown_cost_requests` counts it, and no total includes it. |

Verify the pinned bytes with `sha256sum --check SHA256SUMS`. The samples are the
replies of the real verdict and status handlers. To regenerate them, set
`ASTROCYTE_WRITE_BUDGET_UNPRICED_VECTORS` to a writable output directory, run
`cargo test --workspace --locked budget_unpriced_v1_served_vectors`, and copy the
generated JSON and `SHA256SUMS` here.
