# Origin

Entorhinal's recorded `context.session` requests and replies that carry the
memory-pack members: a `role` on a memory-profile pin and the project's pack
record (`project_pack`). Copied unchanged from the entorhinal repository,
`test-vectors/memory-pack-v1/`, tag `memory-pack-v1` (commit `830fa1d`).
The sha256 of `SHA256SUMS` is
`aa6a79bd167435c06d07d2287efe51df47c7e98960c455e5eeaf0bfdada83bd8`.

Each file is a list of exchanges; `reply` is the answer the real handler gave.
`no-project.json` is an assistant without a project: its answers have no
`project_pack` member at all (never `null`).
