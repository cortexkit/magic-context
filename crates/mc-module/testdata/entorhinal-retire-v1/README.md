# Entorhinal answers a retire reads

Copied byte for byte from the `cortexkit-agent-identity` crate's bundled
vectors (`test-vectors/`), which are themselves unchanged captures from the
agent registry's handler:

| File | From | SHA-256 |
|---|---|---|
| `agent-resolve.json` | 0.1.5 `agent-identity-reads-v1/agent-resolve.json` | `61bd7dd81ebf1ec1473af3f053ad6d8f3c6a4685a2fcb164f6f5dc1a5b62a7d9` |
| `agent-resolve-merged.json` | 0.1.5 `agent-identity-reads-v1/agent-resolve-merged.json` | `3f607558b51535d350d6d8d0fc082b820423828fdfd65c28040b7743b1a8b9c8` |
| `agent-list-include-gone.json` | 0.1.7 `agent-identity-reads-v1/agent-list-include-gone.json` (registry tag `agent-identity-reads-v1.4`) | `b488e24b8dc78ba672f9004629512528f591930ef44e1510ac26b398c3dc351f` |
| `sessions-delegated.json` | 0.1.6 `agent-sessions-v1/sessions-delegated.json` | `b210b3e6b3e0530cf0cb0cf8be597a2ea76ef72dea342a7de3d294abb2511c16` |
| `sessions-head-runners.json` | 0.1.6 `agent-sessions-v1/sessions-head-runners.json` | `456de5746366ed03ada08c35716f042393fe5e3cac00a018db10687a6f72f99e` |
| `sessions-held-on.json` | 0.1.6 `agent-sessions-v1/sessions-held-on.json` | `12d112208ca459bd80dab2f1956a8ad1a4661e7d8f4210a64c6733199b8c5329` |
| `sessions-open.json` | 0.1.6 `agent-sessions-v1/sessions-open.json` | `a92b2ff10aa68854acc39e883e2ba080a84db5cfc28fa1b51d2fe9df5a8661c0` |
| `sessions-open-roles.json` | 0.1.6 `agent-sessions-v1/sessions-open-roles.json` | `b66bfdf777147335d40a7278c03b64d926cd8ffef9d97e7c2350167c238f5f50` |

The `sessions-*` files are the agent registry's `agent-sessions-v1.16` tag.
`agent-resolve.json` holds a live head, a live hire, a retired agent, an
unknown one and three refusals of malformed requests; `agent-resolve-merged.json`
the merged agent and the agent it was merged into. Of the session lists,
`sessions-open.json` is the paged one (two pages of one row, the first with a
`next_cursor`), and `sessions-head-runners.json` and `sessions-held-on.json`
hold rows whose runner is null.

`agent-list-include-gone.json` holds three pages of `agent.list` with
`include_gone` (live agents, then gone ones by reason, the last page without
`next_cursor`), a page without `include_gone`, and four refusals.
