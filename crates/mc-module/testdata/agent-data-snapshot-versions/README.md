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
