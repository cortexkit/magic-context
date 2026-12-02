# agent-retired-chats-v1

Samples of `agent.retired_chats`, recorded from entorhinal's real handler by
`agent_retired_chats_records_match_published_file` in
`crates/entorhinal-module/src/served_vectors/agent_retired_chats.rs`. Every
agent state was built through the store's own write paths: create, merge,
dispose (retire), session registration and a move's activation checkpoint.
`SHA256SUMS` pins the bytes of `agent-retired-chats.json`.

Each record is `{request, principal, reply}`: `request` holds the exact
request bytes, `principal` the route's caller, and `reply` the reply bytes as
served. Object keys in replies are sorted; readers must not depend on key
order.

## The operation

`agent.retired_chats {cursor?, limit?}` lists every chat on this computer
whose agent is retired with reason `deleted`, either directly or at the end of
a chain of merges. It is answered only to `reserved:magic-context`; every
other caller, the operator's `Direct` route included, is refused
`caller_forbidden`. `limit` defaults to 100 and must be 1 to 500. Unknown
request fields, a bad limit and a cursor this operation did not issue are
refused `invalid_request`.

Reply: `{"result": {"chats": [...], "next_cursor": string|null, "caught_up":
bool, "incarnation": string}}`. Each chat:

- `retired_agent_id`: the agent retired with reason `deleted` at the end of
  the merge chain.
- `agent_id`: the agent the binding is recorded under. It equals
  `retired_agent_id` when that agent was retired directly; otherwise it is an
  agent merged, possibly through several merges, into the retired one.
- `opened_here`: whether a host session was opened for this binding on this
  computer.
- `harness`, `session`: the host harness and session id when `opened_here` is
  true; both null when it is false.
- `ref_kind`, `ref`: the binding's session reference, its primary key. Match a
  chat not opened here by `(ref_kind, ref)`, the reference received when the
  agent's data was imported.
- `role`: `"delegated"` for delegated work; omitted for a head session, the
  same rule as `agent.sessions`.
- `also_held_by`: `[{agent_id, harness}]`, every other binding on this
  computer that holds the same session id under a different harness and whose
  agent is not in this chat's retired chain (any status), sorted by
  `(agent_id, harness)`. Empty for almost every chat, and always empty when
  `opened_here` is false. A non-empty list means another agent's binding
  names the same host session id.

Chats are sorted by `(retired_agent_id, ref_kind, ref)` and paged by keyset
over that order, so a cursor stays valid while chats are added. Each page is
read in one store snapshot. `next_cursor` is null on the last page; pass it
back unchanged as `cursor` to read the next one. The cursor is opaque.

## Records, in order

1. Nothing retired: an empty list.
2. An Alfonso retired directly with two chats, a head chat and a delegated
   one.
3. A retired agent's binding carried in by a move and never opened here
   (`opened_here: false`).
4. A chat reached through one merge: the agent was merged into an agent that
   was then retired.
5. A chat reached through a chain of two merges.
6. A chat whose session id is also held under another harness by a live
   agent (`also_held_by` set).
7. `caught_up: false`: this computer is on a hub and its log tail has not yet
   applied up to the hub head it read at its last connection.
8. A list longer than one page: page 1 with `limit: 2` and a `next_cursor`,
   then page 2 read with that cursor.
9. The refusal for a caller other than Magic Context: `reserved:prefrontal`,
   then `Direct`.

## Reader rules

- **The list only grows,** except that delegated (worker) chats are pruned a
  year after they end. A chat that drops out of the list for that reason was
  already eligible for deletion.
- **Terminal states never revert.** A retired or merged agent never becomes
  live again, registration refuses gone agents, and a merge never moves
  bindings. A listed chat can never later belong to a live agent.
- **`caught_up` is true at the moment of the read** when this computer has
  applied everything up to the hub head it read at its last connection to the
  hub. An entry written elsewhere after that read may not be applied yet. A
  computer that is not on a hub has no log to catch up with and always reports
  true. Right after a restart, before the log tail reconnects, it reports
  false. When `caught_up` is false the list may be missing chats retired
  elsewhere; the chats it does list are still retired.
- **`incarnation` changes on every restart of entorhinal** and says nothing
  about the list's contents. Never compare incarnations to detect changes.
- **Unknown fields mean "decide nothing".** If a reply or a chat carries a
  field this reader does not know, treat that chat (or, for a top-level field,
  the whole reply) as undecided: delete nothing on its strength.
