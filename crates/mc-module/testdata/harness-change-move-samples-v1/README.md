# Same-machine move reply sample

`retry-reply.json` is the standard-output line from retrying `../harness-change-move/forward.json` against a synthetic store after the move committed, before the runner saved any destination state. The first reply and retry reply have exactly the same bytes. `SHA256SUMS` pins that line.

`move-incomplete.json` is the standard-error line for a move whose provisional fences committed but whose destination state could not be saved while `sessions.db` was busy. The runner keeps the source held and reruns the same request.
