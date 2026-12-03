# Same-computer move refusal

`context.states` returns `context-states-session-moved.json` when it names
the old harness and session of a chat that moved to another harness on this
computer. The optional `detail.moved_to` names the destination the gate knows
is now served. `context.head`, `notes.page` and a new `context.watch` for the
old name return the same refusal. An existing watch receives one ordinary
`changes` notification and can read again to get the refusal.

The recorded body comes from the translated-message-ID scenario in
`harness_change_move_app_reads_and_watches_record_the_moved_source`.
