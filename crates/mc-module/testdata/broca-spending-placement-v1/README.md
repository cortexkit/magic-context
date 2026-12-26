# A changed spending approval

Private replay of Model Runner tree `7e71d82a7fe6c46c241a15f7167b11bb04b7c53a` against the
`route-spending-placement-v1-preview` recordings. All sessions and accounts are synthetic.

- `placement.session.send` is a direct error frame body, not a result. Read `code` and
  `detail.cause`. This request never started.
- The other `placement` files describe a message that waited behind a successful turn and
  was refused when it came up. `session.send_status` has `finished` and `error` without
  a receipt. Use its run ID to get the cause from `run.result` or `run.status`. The stream
  reports the error. The head still describes the last turn that actually ran.
- `resumed` comes from a spending pause after a restart. Its original approval no longer
  covers the request. The turn ends with no model call. The head names that turn.
  The three result bodies use the production status and head readers in a test envelope.

In both run errors, read `provider_code: account_selection_final` and
`cause: spending_placement_changed`. Do not parse the English text. Do not retry the old
approval. No new key, price or private detail is disclosed. These samples do not switch on
the new behavior or change any other refusal.
