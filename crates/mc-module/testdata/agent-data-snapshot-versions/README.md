# agent-data-snapshot-versions

Session snapshots as an older ck-mc wrote them into an archive, one per
`context.db` store version that `describe` lists as readable below this
build's own (`agent_data::formats::SHAPES`). A test installs each into a
current store.

- `context-db-113.snapshot`: chat `s1` of the receiver tests' seeded fixture,
  archived by ck-mc at `f179066f35` (store version 113), the bytes its
  release left on the session door. Recorded on the build server from that
  commit's own test fixtures.
