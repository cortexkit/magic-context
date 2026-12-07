# Catalog member v1 served vectors

`records.json` contains four examples produced by `ProjectsHandler::handle_served_request`.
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
3. `member_not_found`: asks for `ck.json`, which is in the archive but is not a
   file in its own inventory. The refusal identifies `detail.field: "path"`.
4. `catalog_consumer_required`: a Direct caller requests the same member as in
   the first case, but is not admitted.

To regenerate the capture from the handler and update the checksums, run from
the repository root:

```sh
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- catalog_member_v1_records_match_published_files
(cd test-vectors/catalog-member-v1 && shasum -a 256 README.md records.json > SHA256SUMS)
```
