# agent-data-snapshot-versions

Session snapshots as an older ck-mc wrote them into an archive, one per
`context.db` store version that `describe` lists as readable below this
build's own (`agent_data::formats::SHAPES`). A test installs each into a
current store.

- `context-db-113.snapshot`: chat `s1` of the receiver tests' seeded fixture,
  archived by ck-mc at `f179066f35` (store version 113), the bytes its
  release left on the session door. Recorded on the build server from that
  commit's own test fixtures.
- `context-db-114.snapshot`: chat `s1` from the same receiver fixture,
  recorded on the build server using ck-mc at `f45f7e50bd` (store version
  114), before migration 115 added the local import tables.
- `context-db-115.snapshot`: chat `s1` from the same fixture, archived on
  the build server by the receiver test at `5ad4d5676` (store version 115),
  before migration 116 added the local keeper tables.
- `context-db-116.snapshot`: recorded on the Linux build server from
  `6c629a38381c32bc3c12ad3a7568affb8aa27590`. In the receiver tests' synthetic
  `machines(&["s1"])` store, call `seed(&conn, "s1", PROJECT)`, insert history
  row `(19, "s1", 1, "cjk-witness", "user", "a中文b")`, and record
  `snapshot::read(&mut conn, &key("s1")).unwrap().bytes`. The wire format
  leaves the machine-local index row out. The 117 restore test checks
  that the ordinary writer indexes the original text for phrase search
  after restoring the chat, even if the receiver's history walk is done.
- `context-db-117.snapshot`: recorded on the Linux build server from
  `de98f0469522b91eabfdc6923e005da69c422460`. Use the same `machines(&["s1"])`
  and `seed(&conn, "s1", PROJECT)` fixture, then record
  `snapshot::read(&mut conn, &key("s1")).unwrap().bytes` without adding the
   separate word search witness.
- `context-db-118.snapshot`: the same seeded chat in a schema 118 database,
  recorded on the Linux build server with `record_context_118_snapshot`.
  Set `MC_RECORD_CONTEXT_118` to the output path and run the ignored test
  by name. Migration 119 adds only local removal reviews and does not change
  the tables carried by this snapshot.
- `context-db-119.snapshot`: the same seeded chat in a schema 119 database,
  recorded on Linux using the ignored `record_context_119_snapshot` test
  with `MC_RECORD_CONTEXT_119` set to the output path. Its SHA-256 agrees with
  the prepared snapshot in `../agent-data-legacy-move-journal.json`:
  `3b7990fab921039df430dfa91de863ef262e297c8323d55497526bdbe09a444f`.
  Migration 120 adds only local removal state; the carried tables are unchanged.
- `context-db-120.snapshot`: the same seeded chat in a schema 120 database,
  recorded on Linux using the ignored `record_context_120_snapshot` test
  with `MC_RECORD_CONTEXT_120` set to the output path. Its SHA-256 is the one
  `release_tests.rs` pinned while the build was at version 120:
  `af6cfbf7dd9a60bb1f1e8ede734bbc3e9dd1fd996585065f504df7ec63b02f5e`.
  Migration 121 adds only the names under which moved chats' message rows are
  stored on this computer; the carried tables are unchanged.
- `context-db-121.snapshot`: the same seeded chat in a schema 121 database,
  made from the 120 snapshot by changing the version in its header, the only
  byte that differs. Its SHA-256 is the one `release_tests.rs` pinned while
  the build was at version 121:
  `73e328f25844df63ddd940f73fb4e18602c49a7b1d9789b60a7f3a3ec06d8d10`. The
  ignored `record_context_121_snapshot` test writes the same bytes with
  `MC_RECORD_CONTEXT_121` set to the output path. Migration 122 adds what
  memory and note numbers mean to a chat, which this snapshot doesn't have.
- `context-db-122.snapshot`: the same seeded chat in a schema 122 database,
  recorded on Linux using the snapshot recorder from
  `d7434c43404ff1f5eeae833540f542ef231068a1`, without rolling back that
  build's current schema. Its SHA-256 is
  `fa086a0a852baf597b47ce1fa5eee7d5440dc1ba8aed1f5578ae10fbd04f830d`.
  Migration 123 adds only the local summary word index; restoring the chat
  builds postings from the carried summary rows.
- `context-db-123.snapshot`: the same seeded chat in a schema 123 database,
  recorded on Linux using `record_context_123_snapshot` with
  `MC_RECORD_CONTEXT_123` set to the output path. Migration 124 adds two
  local retirement indexes and the compatibility mark, none carried by the
  snapshot.
- `context-db-124.snapshot`: the same seeded chat in a schema 124 database.
  Only the schema number in the header changes. Its SHA-256 is the one the
  release test pinned at schema 124:
  `bf2bd56f3acd4594d9593c37d26727ead6d837c4cf63e0e7e3e6941ab20288ea`.
  Run `record_context_124_snapshot` with `MC_RECORD_CONTEXT_124` set to the
  output path to record it from a schema 124 store.
