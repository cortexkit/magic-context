# Memory pack v1.4

These are `context.session` requests and replies from the real handler on a
scratch store. `project-pack-unset` has a project but no recorded pack;
`project-pack-set-missing` has a record without local archive bytes;
`project-pack-set-local` has the archive, and `project-pack-set-blocked` has the
same local archive plus a blocking registry status. `agent-part-via-persona`
shows an agent-role dependency pin beside its persona root and a project pack.
`no-project` is an assistant and has no `project_pack` member.

`project-pack-v1.4-certified` records `@cortexkit/memory-swe` with its exact
`@cortexkit/memory-base` dependency; both archives are local and both publishers
are certified. `project-pack-v1.4-third-party` records a third-party project pack
with an empty resolved closure and an agent memory-profile pin. Both publishers
give their scope and omit `first_party`. `project-pack-v1.4-unresolved` records
an older project-pack record with local archive bytes but no recorded closure,
before the first background fetch pass resolves it on this computer.

`cutover.json` records `context.project`, `context.session`, and
`project.get_pack` on two computers advertising their real node records,
before and after the background worker converts a versioned project pack
to a name-only assignment backed by the shared install lock. All three
replies still report `set` with the same version and hashes. The context
replies retain the publisher object. Neither computer has a cached dependency
resolution for the pack in this fixture. The changes are:

- On both computers, the context `stamp.generation` and `stamp.logPosition`
  advance, as does `agent.generation` in the session reply.
- On the writer, verification changes `status` from `null` to available and
  unblocked. It also fetches the archive, so all three replies report
  `local: true` before activation. The peer receives the lock but not the
  writer's verified status or archive.

The v1.4 publisher object also changes the existing `project-pack-set-missing`,
`project-pack-set-local`, `project-pack-set-blocked`, and `agent-part-via-persona`
samples. Other existing samples are byte-identical.

`set-pack-reply` and `clear-pack-reply` are the results of served Direct writes
with operator confirmation. The four remaining `set-pack-*` samples are
refusals before the confirmation: a non-project role, an untrusted publisher
key, a blocked exact version, and an unknown project.

The `pack-change-preview-*` samples are `project.pack_change_preview` replies
served to the phone on the same kind of scratch store. They show an affected
memory count, no Magic Context capability, a Magic Context refusal that does not
block a change, and an unknown project. `pack-change-preview-clear` shows a
count and the fallback pack chosen for the project's domain. In
`pack-change-preview-clear-old-module`, an older Magic Context rejects the
clear request and the read reports `clear_not_counted`. Counts and defaults are
supplied by a fixture Magic Context transport; target and current pack
identities come from the real handler.

Regenerate the context, write and preview samples with these commands, then refresh
`SHA256SUMS` with `sha256sum *.json` in this directory:

```sh
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --locked -- memory_pack_v1_records_match_published_files
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --locked -- memory_pack_v1_4
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --locked -- project_pack_write_served_samples_and_context
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --locked -- project_pack_preview_served_samples
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- catalog_install_target_cutover_preserves_project_pack_reads
```
