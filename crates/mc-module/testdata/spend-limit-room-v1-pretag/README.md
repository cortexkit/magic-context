# Does a spending limit still hold? (`spend-limit-room-v1`)

For a caller that waits because a limit refused its run. Each file holds the
limit from that refusal (`refused_by`), a later exchange of
`spend.limits.status`, and what the caller should conclude from the two
(`limit_still_holds`). The refusals and replies come from the real handlers; the
key, the agent and the runs are made up.

In every file a first run has reserved $9 of a $10 limit, and a second one for
$3 was refused.

| File | What happened after the refusal | Limit still holds |
| --- | --- | --- |
| `key-month-full.json` | Nothing. There is $1 of room, as at the refusal. | yes |
| `key-month-raised.json` | The person raised the limit to $20. | no |
| `key-month-removed.json` | The person removed the limit. The key has no row any more. | no |
| `key-month-just-released.json` | The first run gave its reservation back. It still counts for two minutes, because its bill can arrive late. | yes |
| `key-month-room-again.json` | Two minutes later. `reached` stays true, although the whole limit is free. | no |
| `fonso-default-day-full.json` | Nothing. The limit comes from the default for all Fonsos. | yes |
| `fonso-default-next-day.json` | The next day began. The Fonso has no row yet; `alfonso_default` holds the limit. | no |
| `overall-day-full.json` | Nothing. | yes |

## The rule

Find the row that the refusal names: `overall`, or `alfonso`, `project` or
`sign_in` under its `id`, then `day` or `month`. For a Fonso without a row, take
the limit from `alfonso_default`, with nothing spent. The limit no longer holds when

- the period has no `limit_nanos`, or
- its `resets_at_ms` is later than the refusal's, or
- there is more room than at the refusal. The room then was
  `limit_nanos - spent_nanos` of the refusal; now it is
  `limit_nanos - (priced_nanos + held_nanos + estimated_nanos)`. Neither is
  below zero.

Don't go by `reached`: it stays true for the rest of the period once the limit
was hit. After another refusal, compare with that one.

Verify the files with `sha256sum --check SHA256SUMS`. To write them again, run
`ASTROCYTE_WRITE_LIMIT_ROOM_VECTORS=1 cargo test --locked -p astrocyte-module --lib budget_limit_room`.
