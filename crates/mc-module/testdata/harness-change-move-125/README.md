# Harness change and move witnesses at context schema 125

Schema 125 adds the offline move's local tables. The compatibility mark stays
at 124 until such a move starts.
The snapshots carry the same rows as at schema 124, but their headers name 125.
The corresponding journal, store and snapshot digests differ. The fixture
`source-prepare-at-124.json` retains the last published schema 124 prepare reply
so the install test can reconstruct and verify that older payload.
