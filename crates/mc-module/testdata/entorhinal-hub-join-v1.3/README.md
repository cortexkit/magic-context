# Hub join v1

These are management-operation request and reply samples from the real
entorhinal handlers. The join fixtures use live NATS hubs and a scoped key
provider with separate epoch-1 keys for each fleet. The target fleet serves
the joining computer's signed key requests. Until the vault holds the target keys
alongside the current fleet's keys, the join replies `join_keys_pending`.

- `join-report.json` shows a review and report refusals, including the count
  of unsettled writes in `pending_writes`.
- `join-report-empty.json` shows `done` without review for an empty registry.
- `join-report-removed.json` shows the refusal when the target fleet has removed
  the joining computer and it must be readmitted first.
- `join-apply.json` shows Direct confirmation refusals and the durable result.
- `join-status.json` shows all four durable/observable states. Watch `registry`
  in the account-local `entorhinal.changes` KV bucket and re-read join status;
  when it is `done`, consume `id_changes`.
- `join-history.json` shows no completed joins, an arrival with no id changes,
  a join with project and agent id changes, and two joins that rename the same
  project in succession, read before and after a module restart. Use join
  history to catch up on every completed join, and join status to see a join in
  progress.
- `join-status-agent-names.json` shows two completed joins. The first has a
  project ID remap, an agent ID remap, and an `agent_name` change. The second
  has only an `agent_name` change. In each join the target fleet claimed the
  carried agent's name after review, so apply renamed the agent without changing
  its ID. The `agent_name` entry gives `agent_id`, `old_name`, and `new_name`.
- `join-history-agent-names.json` shows the same two joins in sequence order
  (`seq`). Both rename the same agent, so the first `new_name` is the second
  `old_name`.

**Key and divergence.** Key each applied join by `(seq, hub_id, done_at_ms)`
and apply joins in `seq` order. If the returned list contains an applied `seq`
with a different `hub_id` or `done_at_ms`, or omits an applied `seq`, the
histories have diverged. This can happen when this computer's entorhinal store
is restored from a backup older than a join the reader already applied: a
later join can reuse that `seq`. Stop, report the divergence, and apply
nothing from the reply.

**`incarnation`.** Entorhinal draws a random id at each start. It says nothing
about the store's contents. Never compare incarnations to detect changes in
join history.

`hub.move_status` gains `join_pending`, meaning the selected hub holds a
separate fleet. `hub-move-v1` remains unchanged. A later position mismatch
under a shared first entry still means `fenced`.

The first `summary` line is the confirmation question; print all lines
verbatim. The digest is the lowercase SHA-256 of the structured report with
recursively sorted object keys and no insignificant whitespace. It excludes
`state`, `summary`, and `report_digest` itself. Supply it unchanged to apply.
The saved report's project and agent ids are preserved across retries; only a
head merged into another agent appears as an agent id change.

To regenerate these samples from live NATS hubs, install `nats-server` and make
it available on `PATH`:

```sh
ENTO_WRITE_SERVED_VECTORS=1 cargo test --workspace --all-targets --locked -- hub_join
(cd test-vectors/hub-join-v1 && shasum -a 256 *.json > SHA256SUMS)
```
