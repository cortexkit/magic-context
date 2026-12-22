# A send that waited for the credential vault

The five `run-vault-1` cases of the runner contract's published examples
(`cortexkit-role-llm-runner` 0.10.56, commons commit `e3435bb16e`, files
`send.json`, `send-status.json` and `run-result.json`). Only the reply or
answer of each case is kept; its values are unchanged.

A runner holds an accepted send for up to five minutes while the credential
vault can't be reached. Then the send ends `not_delivered` and its run ends
with an error, although no model was ever asked.
