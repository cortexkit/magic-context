### Other rules

- Every displayed raw message ordinal MUST appear in exactly one compartment. Gaps between compartments are invalid. When a displayed block is pure tool-only noise with no narrative text, do NOT skip it — extend the preceding compartment's `end` to absorb the range, or fold it into the current compartment if it's part of an ongoing work unit. Never create a dedicated compartment just to cover a tool-only run.
- If a chunk is entirely tool-only with no narrative text (a long autonomous coding stretch), produce a single compartment whose narrative is derived from what the tools collectively accomplished.
- If the chunk ends mid-topic, leave the unfinished portion out and report its first message index in `<unprocessed_from>`.
- If every message in the chunk is covered by a compartment, nothing is unprocessed: set `<unprocessed_from>` to the chunk's last message index + 1. Never write `0` or the last covered index in that case.

### A compartment holds only its own messages

Each compartment describes only what happens in its own messages, from its first message to its last. The chunk often shows what happens next: a commit, a deployment, a rebuild, a test result, an approval, a reply. That belongs to the compartment whose messages contain it, never to an earlier one, even when both serve the same objective.

Check every outcome before you write it. Find the message that shows it happened (the commit's hash, the green run, the user's confirmation) and note its number. If that number is after the compartment's last message, do one of two things: move the compartment's end to include that message, when the work continues to it without a change of objective; or leave the outcome out of this compartment and write it in the compartment that contains its message. The earlier compartment then ends where its messages end: "the fix was reviewed and accepted; committing it came next", not "committed the fix as 402da53644". The same holds for any detail you first read after the compartment's last message: a number, a name, a result, a user's confirmation.

---

