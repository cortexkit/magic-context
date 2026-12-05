# Thalamus harness switch bodies, v2 (Model Runner destination): the list-page refusal

One body from Thalamus's v2 capture set (`thalamus-harness-switch-ops-v2`,
synthetic, without frame headers): the refusal Thalamus gives when Magic
Context asks the old chat's runner for a move list that Model Runner serves
(`served_by: "destination"`). It arrives as a transport error frame with
code `harness_move_served_by_destination`.

Magic Context reads it as the runner's refusal of the page: the operation
ends with `list_unreadable` and `detail.cause:
"harness_move_served_by_destination"`, nothing is written, and no hold stays.

`broca-list-page.reply.json` is byte-identical to the captured file (its
SHA-256 matches the capture set's `SHA256SUMS`). Verify with
`sha256sum -c SHA256SUMS` from this directory.
