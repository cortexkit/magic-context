# Legacy import scale observations

One Linux x86-64 run on a 4-vCPU, 18-GiB build slot, using Cargo's test profile
with default features. Each generated chat contains 100,000 listed messages,
100 summaries, 100,000 legacy tags, and 100,000 history search rows. The last
message is left in the raw tail and has one queued drop. Both inputs use WAL;
the test compares the old main file and WAL before and after the operation.
Only the fixture supplies listing and list-page responses. The service, backup,
snapshot upgrade, copying, replay, and view builder are the real handlers.

| Legacy schema | Longest observed chat hold | Snapshot time | Snapshot file size | Run through final reply |
| ---: | ---: | ---: | ---: | ---: |
| 95 | 6,738.354 ms | 736.831 ms | 44,855,296 bytes | 8,074.916 ms |
| 105 | 6,443.534 ms | 204.904 ms | 45,350,912 bytes | 8,224.683 ms |

The hold is the longest continuously observed source-chat hold in the import
gate, sampled about every millisecond. It is a lower bound, not a SQLite
write-lock duration. Snapshot timing measures a separate call to the production
backup-and-upgrade function, and size is its returned private database file
before it is deleted. Run time includes paging, client-side hashing and
polling through any `running` response. The test verifies imported row counts
and the final checkpoint; there is no timing or size threshold.

Reproduce the observations with:

```sh
cargo test -p mc-module --locked --test mc_import_end_to_end report_import_limits_on_a_generated_100k_message_chat -- --exact --ignored --nocapture
```

No test sent `mc-import/v1` requests through a real daemon. The module uses a
separate `mc.db`, but its request handler in `src/transport.rs` has no backend
to route those requests to the import functions. The general
`bash scripts/wire-gate.sh` passed separately. It tests, among other things,
moving sessions between two computers through `agent-data/v1`, not import
from a legacy plugin store through `mc-import/v1`.
