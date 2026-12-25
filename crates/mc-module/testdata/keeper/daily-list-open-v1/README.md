# daily-list-open-v1

Two sealed bodies of the `memory_keeper_list` v1 event with the `open` member,
for the Basal flow that turns the body into a notice. Each file holds the
exact bytes of one body, without a final newline. All memories are synthetic.

- `more-open-than-listed.json`: 100 proposals wait for an answer and the body
  has room for some of them. `open.count` is the number of open proposals of
  the project, without those held back because they contradict a newer one.
  `open.read` is the `ctx_memory` call that reads them all, a
  page at a time; print it as it is.
- `none-open.json`: no proposal waits, so the body has no `open` member.
  `open.count` is never 0.

`SHA256SUMS` covers the two bodies; the sums are the digests that
`events_get` serves with them. From the repository root, regenerate all three
files with:

```sh
MC_KEEPER_LIST_SAMPLES_OUT="$PWD/crates/mc-module/testdata/keeper/daily-list-open-v1" \
  cargo test -p mc-module --lib --locked daily_list_open_samples_are_current
```
