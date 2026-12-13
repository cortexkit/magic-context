`catalog-list.accepting.reply.json` and `catalog-list.replaced.reply.json`
are verbatim `catalog.list` replies from the Subconscious daemon's
`vectors/catalog-state-v1/` corpus (tag `catalog-state-v1`, commit `cbb95ed50`).

The original sample provider has a test-only capability and no nonce. Dreamer
tests add the role's routing capability in memory, and add nonce verification
only in cases where a ready provider should be eligible. The corpus does not
include `starting`, terminal, or empty replies; tests derive those cases from
the captured drain reply.
