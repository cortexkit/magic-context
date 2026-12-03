# Same-machine move reply sample

`retry-reply.json` is the standard-output line from retrying `../harness-change-move/forward.json` against a synthetic store after the move committed, before the runner saved any destination state. The first reply and retry reply have exactly the same bytes. `SHA256SUMS` pins that line.
