# Entorhinal catalog recordings

Entorhinal owns these wire recordings. Each directory is a byte-for-byte copy
of the upstream directory of the same name under `test-vectors/`, with its
`SHA256SUMS`. Check a copy with `shasum -a 256 -c SHA256SUMS` inside it. The
module tests read these tracked copies, not another checkout.

| Directory | Entorhinal commit | SHA-256 of `SHA256SUMS` |
| --- | --- | --- |
| `catalog-member-v1` | `main` at `7c0d4429` | `fb36920b7b9c9f1b52064cb93863dda30e9b3b8669cc5205a2f66210262ce583` |
| `catalog-consumer-v1` | `main` at `7c0d4429` | `a282adc2b84d34b13fba6a43ec665352f9ccf673c072c02e031b6bd88ec76b22` |

- `catalog-member-v1`: `catalog.read_member` requests and replies. `records.json`
  holds the original four cases; `manifest-check.json` serves `ck.json` and
  `manifest-mismatch.json` refuses it with `blob_corrupt`.
- `catalog-consumer-v1`: the `catalog_consumer.check` and
  `catalog_consumer.prefetch` params Entorhinal sends a consumer module, with
  and without `agent_id`, with a memory pack and its base at `root: false`, and
  the accepted and refused replies, including a refused prefetch.
