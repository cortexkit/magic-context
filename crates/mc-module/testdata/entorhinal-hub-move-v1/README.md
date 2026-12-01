# Hub move v1

These samples come from the Entorhinal management handler. The requests and replies
cover admitting and replaying a hold, cancelling it, status before and after expiry,
status during seeding or a fence, and the operation-specific refusals. All times are
milliseconds since the Unix epoch. A monotonic timer measures the remaining hold once
the process is running, so a wall-clock change does not extend an active hold.

Claim generations are compared from the signed records. Role leases are not copied.
The first valid role preference to land wins: the signed preference has no ordering
field. A conflicting preference means one computer's old cache lagged; the operator
can set the preference again on the new hub.

Regenerate with `ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- hub_move_served_vectors_and_monotonic_hold`.
Verify with `shasum -a 256 -c SHA256SUMS` from this directory.
