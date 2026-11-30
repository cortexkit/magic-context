# Memory pack change preview, schema 1 (including clear)

Each JSON file pairs `memory.pack_change_preview` parameters with the module's
answer. The 20 JSON files from [`memory-pack-preview-v1`](../memory-pack-preview-v1/)
are included byte for byte. Those requests pass `manifests`, a non-empty array
of published `ck.json` manifests with the proposed pack first. Their answers
never include a `default` member.

A clear request has `schema: 1`, a `project_id` and `clear: {"domain": ...}`
instead of `manifests`. `domain` is a non-empty string or `null` if the project
has no domain. It is the only member of `clear`. Sending both forms or neither
returns `invalid_params` with field `manifests`; a malformed `clear` alone returns
`invalid_params` with field `clear`.

A clear answer adds `default` to the normal result:

- `{"state":"chosen","name":...,"version":...,"selected_by":"bundled_default"}`
  selects the bundled coding pack when the domain is `null`.
- The same `chosen` shape with `selected_by: "domain_default"` selects the one
  installed or bundled project pack that both serves the domain and declares it
  in `default_for`.
- `{"state":"unresolved"}` means no pack matches that domain.
- `{"state":"conflict","candidates":[...]}` means more than one pack matches;
  the candidate names are sorted.

A chosen pack maintains the categories it declares or inherits. With either
`unresolved` or `conflict`, nothing is maintained: every active (including
permanent), unexpired project-level row belonging to the project is counted.
These are successful answers, not refusals. `unmaintained.by_category` is sorted
by category id.

## Wire replies and refusals

A successful call returns a normal reply with JSON bytes `{"result": {…}}`.
A refusal arrives instead as a module error frame in the subc daemon protocol:
`HandlerOutcome::ErrorWithDetail` with `code`, `message` and `detail`, or
`HandlerOutcome::Error` with just `code` and `message`. The caller's SDK sees a
module error, including the detail when present. A sample's `{"error": {...}}`
is only a wrapper around those fields; the module never sends that object as
a successful reply.

| Refusal code | Detail |
| --- | --- |
| `invalid_params` | `{"field": "…"}` identifies the rejected parameter or envelope field. |
| `manifest_unreadable` | `{"index": 0, "reason": "…"}` gives the zero-based index of the offending sent manifest and a diagnostic reason. Applies only to the `manifests` form. |
| `store_unavailable` | None. The memory store could not be read. |

## Samples

The clear cases are `clear-bundled-default`, `clear-domain-default`,
`clear-unresolved`, `clear-conflict`, `clear-zero`, `clear-both-forms`,
`clear-neither-form`, and `clear-malformed`. The clock is fixed at
`1800000000000` ms. Except for `clear-zero`, the clear samples use one
`base:preferences` row, two `swe:naming` rows, and one `example.desk:people` row,
all active or permanent project-level rows of `pj-sample`. The installed
`@example/memory-clear` pack at `1.0.0` serves and defaults to
`@example/domain-clear` and inherits `base:preferences` from
`@cortexkit/memory-base`. For the conflict, `@example/memory-clear-a` and
`@example/memory-clear-z` both serve and default to `@example/domain-clear-conflict`.

`SHA256SUMS` pins the generated JSON bytes. To regenerate from the repository
root, run:

```sh
MC_PACK_PREVIEW_SAMPLES_OUT="$PWD/crates/mc-module/testdata/memory-pack-preview-v1.1" \
  cargo test -p mc-module --lib --locked memory_profile::preview_tests::pack_change_preview_clear_samples
```

Without the environment variable, the test compares the legacy JSON bytes
against v1, regenerates the clear examples in memory, and checks the committed
bytes and checksum list.
