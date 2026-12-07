# Entorhinal memory context recordings

Entorhinal owns these wire recordings. Each directory is named for the
upstream directory under `test-vectors/`, grouped by the format served before
and after `memory-pack-v1.4`. Copies of the upstream recordings and their
`SHA256SUMS` are unchanged. The older `memory-pack-v1` copy holds only its
six recorded session-read files.

| Directory | Entorhinal tag and commit | SHA-256 of `SHA256SUMS` |
| --- | --- | --- |
| `pre-1.4/memory-context-v1` | `hub-only-samples-v1`, `291c1ed` | `d66b9e6af0efaea7e15643e510b261e6344f67003f2139a6a2175a7293c1f762` |
| `pre-1.4/memory-pack-v1` | `memory-pack-v1`, `830fa1d` | `aa6a79bd167435c06d07d2287efe51df47c7e98960c455e5eeaf0bfdada83bd8` |
| `v1.4/memory-context-v1` | `memory-pack-v1.4`, `59f3894895bbf1c6906d1b81790f41685541559c` | `f31018869ecf969a1f3d50704706e90c4981920b440e52eb1acf9704bead7d7f` |
| `v1.4/memory-pack-v1` | `memory-pack-v1.4`, `59f3894895bbf1c6906d1b81790f41685541559c` | `3ffc9b26b17724afad13b83f06b9f485c5904d70e801de8143a13403c44e0077` |

Each context sample is a list of exchanges; `reply` is the served answer.
The upstream `docs/memory-context.md` at the matching tag describes the
wire format, including `project_pack`. In both versions an agent with no
project has no `project_pack` member at all. In v1.4, an absent `dependencies`
member on a set project pack means the closure has not been resolved on
that computer; an empty list means the resolved pack has no dependencies.
The module tests read the tracked copies, not another checkout or internal
documentation. The full v1.4 sets also contain operation recordings for
Entorhinal writes and pack previews; these are not context replies.
