# Causes for the app reads

Each answer shows the original refusal with one new entry in `detail.causes`.
One cause has no sample: `store_unreadable` is the module's answer to CortexKit after a restore, never to an app.
`causes-magic-context.json` is the published list; `en.ftl` and `steps.json` are translator inputs.
Regenerate the wire samples and checksums with `MC_REGENERATE_APP_READ_SAMPLES=1` and the `app_read_cause_samples` test filter.
