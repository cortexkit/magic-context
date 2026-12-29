# Unmanaged project served recordings

These are real Entorhinal handler requests and replies for machine-local
personal project identities. `project.ensure_unmanaged` creates or reuses an
identity without granting folder approval. Magic Context creates unopened
identities; the Thalamus harness marks a project opened, so a later removal
keeps it. `project.remove_unmanaged` also keeps managed and unknown IDs.

Default `resolve` hides unmanaged identities. Opt-in `resolve` and
`context.project` can return one, and `project.unmanaged_root` reads its folder
by ID. Opt-in `resolve_project_id` with `include_unmanaged: true` distinguishes
live managed (`current`), merged (`alias`), live local unmanaged (`unmanaged`,
carrying `root` and `unmanaged: true` even if the folder is missing on disk),
explicitly removed managed projects (`gone` with `gone: true`), and IDs never
seen on this computer (`unknown` with `gone: false`, including after
`project.remove_unmanaged`). Older Entorhinal builds ignore `include_unmanaged`
and return the legacy `current`/`alias`/`gone` reply. `promote-before-and-after.json`
records that managed registration keeps the same project ID, drops the
`unmanaged` flag, and removes the local unmanaged row. The registration still
requires normal folder confirmation.

The recorder substitutes fixture paths, generated IDs and checkout incarnation
tokens consistently; it preserves the served reply's key order. `SHA256SUMS`
pins the JSON files. Regenerate and verify from the workspace root:

```sh
ENTO_WRITE_SERVED_VECTORS=1 cargo nextest run --workspace --all-targets --locked -E 'test(unmanaged_projects_match_served_vectors)'
cargo nextest run --workspace --all-targets --locked -E 'test(unmanaged_projects_match_served_vectors)'
```
