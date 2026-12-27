# Spending check waits

These are runner replies, one subscribe frame, and one side-question refusal
from an opted-in runner while spending limits cannot be checked. They use a
stand-in host, route, and clock, not a person's session.

- `paused.*` shows a run that has already finished a step. It can go on when
  the owner answers. It has no deadline, limit detail, or approval card.
- `queued.*` shows a send that routing has not let the runner hand to its
  host. Its receipt is pending and carries the deadline for the check.
- `started.*` and `unstarted.*` show transient endings after that deadline.
  What a run already finished stays in its result. Only the send that was
  never handed to a host ends `not_delivered`.
- `side-question.refusal.json` shows a side question whose caller's deadline
  was shorter than the runner's 60-second bound.

A wait names its cause, `spending_check_away` ("it's tried again by itself"). An
ending has none for that reason, because nothing is tried again; a send that never
went out says `message_not_delivered`.

`spend_check_published_wire_samples` records and compares these bodies. Set
`THALAMUS_SPEND_CHECK_SAMPLES` to an output directory to record a new set.
