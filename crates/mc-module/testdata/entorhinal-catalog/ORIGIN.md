# Entorhinal catalog recordings

Entorhinal owns these wire recordings. Each directory is a byte-for-byte copy
of the upstream directory under `test-vectors/` with the same name
(`catalog-member-v1`, `catalog-consumer-v1.1`), taken from the tag named in its
`ORIGIN.txt`. Check a copy with `shasum -a 256 -c SHA256SUMS` inside it.

- `member-v1`: `catalog.read_member` requests and replies, and its refusals
  `member_not_found` and `catalog_consumer_required`.
- `consumer-v1.1`: the `catalog_consumer.check` and `catalog_consumer.prefetch`
  params Entorhinal sends a consumer module, with and without `agent_id`, and
  the accepted and refused replies.
