# Catalog member v1 served vectors

`records.json` contains four original examples produced by `ProjectsHandler::handle_served_request`.
The fixture validates a skill package with one inventory file, `guides/brief.md`
(`Read me.\n`), and stores its archive without a recorded pin or plan. The first
three requests use `reserved:plexus`, which declares
`ck-catalog-consumer-plugin/v1` in the daemon catalog. The last uses a Direct
caller and is refused.

Each record contains `case`, `request_bytes`, `outcome`, and `reply_bytes`.
The request and reply are UTF-8 bytes encoded as JSON strings. A `response` is
the exact serialized handler reply; an `error` encodes the handler's structured
refusal as `{code, detail, message}`, not as a transport error envelope.

Cases, in order:

1. `whole_member`: defaults to offset `0` and a chunk limit of 1 MiB, returning
   all nine bytes. `result.bytes` is standard base64 and `result.total` is the
   full member length, not the archive length.
2. `member_chunk`: requests two bytes at offset `5` and returns `me`.
3. `member_not_found` (historical): `ck.json` was refused because it is not in
   its own inventory. The refusal identifies `detail.field: "path"`.
4. `catalog_consumer_required`: a Direct caller requests the same member as in
   the first case, but is not admitted.

The current handler serves the embedded manifest as `ck.json`. In
`manifest-check.json`, the consumer reads it during the first `check`, before
any pin or prepared package exists, and verifies its SHA-256. In
`manifest-mismatch.json`, the same valid archive is refused with `blob_corrupt`:
the fixture deliberately records a different `manifest_sha256` for the archive
in a prepared package.

To regenerate the captures from the handler and update the checksums, run from
the repository root:

```sh
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- catalog_member
(cd test-vectors/catalog-member-v1 && shasum -a 256 README.md *.json > SHA256SUMS)
```
