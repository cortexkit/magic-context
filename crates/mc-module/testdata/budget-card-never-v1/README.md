# Spending Tracker no-card verdicts (`budget-card-never-v1`)

These are synthetic frame bodies for Magic Context embedding spend. The daemon
supplies the spender principal at route bind, outside the request params. The
examples use a $0.01 daily project limit. Requests name a project and a sign-in
but omit `agent_id`. Hold, card and event IDs are fixed examples; callers use
the IDs from real replies.

| Sample | Meaning |
| --- | --- |
| `allow-with-hold.json` | Under the limit, `card: "never"` still allows and places a hold. |
| `refuse-no-card.json` | The request would need approval in `card` mode. It is refused without a hold or card. |
| `refuse-at-limit.json` | In `refuse` mode the same request receives the ordinary limit refusal. |
| `pending-without-policy.json` | In `card` mode the same request without `card` is pending, before filing. |
| `release-hold.json` | The spender releases the hold from the allow reply. |
| `ingest-linked-spend.json` | The report names the allow's `request_id` in `budget_request_id`. The `ledger_link` shows the stored match and priced charge; it is not part of the wire reply. |
| `malformed-unknown-card.json` | An unsupported string value for `card` is malformed. |
| `malformed-media-card.json` | `kind: "media"` cannot set `card`. |
| `role-budget-verdict-request-card-never.json` | The upstream `cortexkit-role-budget` 0.1.8 request replayed in the contract test. |
| `role-budget-verdict-refuse-card-never.json` | The upstream refusal result that the contract test expects inside the served reply's `result` envelope. |

Verify the pinned bytes with `sha256sum --check SHA256SUMS`. See
[SOURCE.md](SOURCE.md) for regeneration.
