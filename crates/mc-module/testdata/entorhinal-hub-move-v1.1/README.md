# Hub move v1

These samples come from the Entorhinal management handler. The requests and replies
cover admitting and replaying a hold, cancelling it, status before and after expiry,
status during seeding, a fence, a pending join, or an unrecorded hub, and the
operation-specific refusals. All times are
milliseconds since the Unix epoch. A monotonic timer measures the remaining hold once
the process is running, so a wall-clock change does not extend an active hold.

Claim generations are compared from the signed records. Role leases are not copied.
The first valid role preference to land wins: the signed preference has no ordering
field. A conflicting preference means one computer's old cache lagged; the operator
can set the preference again on the new hub.

`hub.move_status` states:

- `installed`: the store's hub is running and no hold, fence, or join is active.
- `seeding`: the connection has moved to a new hub whose records are still being copied.
- `fenced`: writes are blocked after a bucket reset or while the log tail is stalled.
- `backfill_incomplete`: the applied hub log or committed epoch is not yet retained.
- `join_pending`: a different fleet was noticed on the new hub and the join has not finished.

`installed_hub_id` is null when no hub has been recorded yet; the reply then still
reports `installed` with `moves_held` false. `join_pending` covers the whole join
from the moment the different fleet is noticed until the apply finishes.

Regenerate with `ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- hub_move_served_vectors_and_monotonic_hold`.
Verify with `shasum -a 256 -c SHA256SUMS` from this directory.
