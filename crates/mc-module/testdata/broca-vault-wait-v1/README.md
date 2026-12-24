# A queued message that waits for the credential vault

A message was queued behind a running turn. When its own turn was due, the credential vault was
just restarting, and the daemon refused to forward the request for the sign-in. The message stays
queued for five minutes from the first such refusal and then ends undelivered.

| File | Meaning |
| --- | --- |
| `waiting.session_send.json` | The reply to the same `session.send` again during the wait. |
| `waiting.session_send_status.json` | The reply to `session.send_status` during the wait. |
| `waiting.session_head.json` | The reply to `session.head` during the wait. It names the turn before, because a head lists no queued messages. |
| `ended.session_send.json` | The reply to the same `session.send` again after the five minutes. |
| `ended.session_send_status.json` | The reply to `session.send_status` after them. |
| `ended.session_head.json` | The reply to `session.head` after them. The last run is the message's, which ended in error without ever starting. |
| `ended.run_status.json` | The reply to `run.status` for that run. |
| `SHA256SUMS` | SHA-256 of every other file here. |

`send_awaits` has exactly the four members shown. `since_ms` is the first refusal and `deadline_ms`
is always 300000 later. Neither moves, whatever else happens to the message, so a restart of Model
Runner shows the same two. When something other than the vault refuses the turn, `send_awaits`
goes while the message stays `pending`. After the deadline the message never runs, so its sender can
send the same words again as a new message.

The replies come from Model Runner's real serve connection, in one process. The test gives the
vault's refusal and moves the clock; nothing leaves the computer. The chat, its text and the ids
are synthetic. The recorder keeps the bytes as they were sent, except that it fixes the ids, the
cursor's digest, the history version and the times that come from the computer's own clock, which
all read 1800000000000. The two times of the wait are the test clock's.

A released Model Runner doesn't send any of this yet: the test turns it on
(`broca_protocol::vault_wait`). To record the set again on Linux, run this from the repository root:

```sh
BROCA_UPDATE_GOLDEN=1 cargo nextest run --locked -p broca-module-serve \
  --features test-clock -E 'binary(=vault_wait_samples) & test(=vault_wait_reader_samples)'
```

Without `BROCA_UPDATE_GOLDEN` the same test fails when Model Runner writes anything else than these
files.
