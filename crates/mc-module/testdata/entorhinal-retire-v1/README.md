# Entorhinal answers a retire reads

Copied byte for byte from the `cortexkit-agent-identity` 0.1.5 crate's
bundled vectors (`test-vectors/`), which are themselves unchanged captures
from the agent registry's handler:

| File | From | SHA-256 |
|---|---|---|
| `agent-resolve.json` | `agent-identity-reads-v1/agent-resolve.json` | `61bd7dd81ebf1ec1473af3f053ad6d8f3c6a4685a2fcb164f6f5dc1a5b62a7d9` |
| `agent-resolve-merged.json` | `agent-identity-reads-v1/agent-resolve-merged.json` | `3f607558b51535d350d6d8d0fc082b820423828fdfd65c28040b7743b1a8b9c8` |
| `fleet-identity.json` | `agent-identity-reads-v1/fleet-identity.json` | `b28ebd11a1a03b214c2f64b8f779c634a9a8d5016773e7a8e2d06b27871db6be` |
| `sessions-delegated.json` | `agent-sessions-v1/sessions-delegated.json` | `b210b3e6b3e0530cf0cb0cf8be597a2ea76ef72dea342a7de3d294abb2511c16` |

`agent-resolve.json` holds a live head, a live hire, a retired agent, an
unknown one and three refusals of malformed requests; `agent-resolve-merged.json`
the merged agent and the agent it was merged into. `sessions-delegated.json`
is the one recorded `agent.sessions` answer (a delegated session), which the
crate checks only as untyped JSON.
