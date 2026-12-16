# Magic Context spend reports v1

These are synthetic `spend.event.ingest` request bodies for replay against the
Astrocyte management surface. Each file contains the exact UTF-8 bytes captured
at Magic Context's outgoing report route. The project and credential IDs
are synthetic, and the per-attempt IDs and timestamps are fixed for replay. The
provider responses are served on loopback; the generator does not contact the
named providers or Astrocyte.

| Request | What it demonstrates |
| --- | --- |
| `voyage-embedding-upkeep.request.json` | Nightly `voyage-4` embedding with 12 billed input tokens, attributed to a project only. |
| `voyage-rerank-search.request.json` | `rerank-2.5` for an Alfonso's `ctx_search`, with 23 billed input tokens attributed to the project, not the Alfonso. |
| `voyage-embedding-no-usage.request.json` | Successful `voyage-4` embedding with no usage count. The billed measurement has neither quantity field. |
| `other-endpoint-embedding.request.json` | Keyed OpenAI-compatible embedding labelled by the configured endpoint's hostname, with 12 billed input tokens. |

From this directory, verify the files with `shasum -a 256 -c SHA256SUMS`.
From the repository root, regenerate with:

```sh
MC_UPDATE_SPEND_REPORT_SAMPLES=1 cargo test --locked -p mc-module --lib spend_report_samples_match_live_wire_bytes
```

Without the update flag, that test compares the live request bytes and the
computed checksum manifest with the checked-in files.
