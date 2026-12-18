# Source

The runner inputs are the published `stopped_estimated` and
`stopped_crash_input_estimated` examples from `cortexkit-role-llm-runner` 0.10.25,
`test-vectors/llm-runner-v1/step-events.json` (commons release `52f93fbc`).
The test assigns synthetic feed identities, sequence numbers and timestamps.
The reported case uses the stopped sample's counts without `estimated` and
adds an explicit provider-reported zero for reasoning. The other cases retain
the published counters and estimate marks unchanged.

Astrocyte admits these inputs through the runner event reader and runs the
same handlers that serve feed reads and subscription notices. The snapshots
contain no captured account, session or provider data.
