# Causes for the app reads

Each answer shows the original refusal with one new entry in `detail.causes`.
Three causes have no samples: `store_unreadable`, `kept_not_written` and `fonso_not_made_here` are answers to CortexKit during a restore, not app replies.
Three more, `summary_without_model`, `summary_approval_changed` and `summary_totals_missing`, stand in the row `summarizer` of an ordinary answer: see `mc-app-read-summarizer-cause-v3` and `mc-app-read-summarizer-spend-limit-v2`.
`messages_lost` stands in the ordinary answer of a search inside a chat: see `mc-app-read-search-messages-lost-v1`.
`causes-magic-context.json` is the published list; `en.ftl` and `steps.json` are translator inputs.
Regenerate the wire samples and checksums with `MC_REGENERATE_APP_READ_SAMPLES=1` and the `app_read_cause_samples` test filter.
