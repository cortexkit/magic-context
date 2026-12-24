# The 0.49 plugin's project settings

What the plugin accepts in a project's `.cortexkit/magic-context.jsonc`, and what the module's
schema (`assets/settings-schema.json`) makes of it. From core 0.25.34 on, the daemon leaves out
the settings of a project file that the schema doesn't take, names them, and uses the rest. An
older daemon refuses the whole file.

- `paths.json`: every accepted path with the shapes of its value and example files. In a path,
  `*` is any key of a map and `[]` an array's items. `outside_schema` marks a setting that the
  plugin's Zod schema doesn't name; `stripped` marks one that the plugin removes from a project
  file unread, so that a value of any shape loads.
- `current-*.json`: project files that together hold every current path in each of its types.
  `older-*.json`: the same for older spellings that the plugin still migrates or removes.
- `comparison.json`: for each path the plugin's shapes beside the module's, and one of `same`,
  `unknown to the module`, `other shape` (with the examples that are refused) or `user only`.

`bun packages/plugin/scripts/project-settings-paths.ts` writes all files but `comparison.json`;
`packages/plugin/scripts/project-settings-paths.test.ts` fails when they are stale. To renew
`comparison.json`, run the test `the_comparison_of_plugin_and_module_settings_is_current` with
`MC_PROJECT_SETTINGS_OUT=<path>` and copy that file here.
