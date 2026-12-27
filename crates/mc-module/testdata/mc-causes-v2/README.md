# Causes for the app reads

Each answer shows the original refusal with one new entry in `detail.causes`.
Three causes have no samples: `store_unreadable`, `kept_not_written` and `fonso_not_made_here` are answers to CortexKit during a restore, not app replies.
`causes-magic-context.json` is the published list; `en.ftl` and `steps.json` are translator inputs.
Regenerate the wire samples and checksums with `MC_REGENERATE_APP_READ_SAMPLES=1` and the `app_read_cause_samples` test filter.
