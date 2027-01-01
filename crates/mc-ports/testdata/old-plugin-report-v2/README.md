# What the old Magic Context plugin's settings mean for the new one, version 2

New in version 2: `settings.own_chats.manage` records the person's choice in `own-chats-memories.json` and `own-chats-nothing.json`.

CortexKit Setup reads this report while it moves a person's own OpenCode and Pi to CortexKit's plugin. Each file is one made-up example: `old_settings` is what stood in the person's settings file (`user`) and in project files, and the other members are Magic Context's answer.

The answer never contains a key, a token, or a `{env:…}` or `{file:…}` reference.

| Member | What it says | What Setup does with it |
| --- | --- | --- |
| `settings` | The person's settings in the new module's own form. Always an object, `{}` when nothing was set. | Writes it as `magic-context.module.jsonc` beside the old file, which stays as it is for OpenCode 1 and Oh My Pi. |
| `choices` | The models that the person chose for summaries and nightly tasks, per app and per project. `choices.left` names those that can't be carried over. | Hands it to AI Model Routing. A project can stand there twice, with `set_by` `person` (a model profile that the person made) and `project_file`. The two never name the same task, so they can be joined. |
| `nightly` | Per app: whether nightly work was on, and which model it used: `named`, `fallbacks_only` or `chat_model` (none chosen; the plugin then used the chat's own, in Pi its default). | Asks nothing. When it was on with `chat_model`, Setup writes the app's default model as an ordinary choice for Routing and names it on its last page. If the app names no default model, nothing is written, and such a task waits and says so in `/ctx-status`. |
| `manages` | `context`: everything as before. `head`: the person had switched compaction off, so the app compacts and Magic Context only adds memories and documents. `nothing`: Magic Context was off. | Passes it on for the chats of these apps. |
| `summaries` | `false` when the person had switched summaries off. | The same. |
| `keys` | Services whose key was in the old file, or named there by a reference: `embedding`, `rerank`. The key itself is never here. | Asks for the key and stores it in the vault. |
| `lost` | Functions that end with the old plugin. | Shows one sentence for each. |
| `left` | Settings that had a value which the new module refuses, by name. Missing when there are none. A setting that the new module simply doesn't have isn't listed: what the person loses by it stands in `lost`, and a key stands in `keys`. | Shows the names. |
| `plugin` | Settings that only the plugin inside the app reads. Missing when there are none. | Passes it on to the plugin. |

## Nightly work

The old plugin did nightly work only when the settings had a `dreamer` member. The new module does it by default for Fonsos, and in a person's own chats only when `settings.dreamer.enabled` is `true`. So the report writes `true` there when it was on. A missing `dreamer.enabled` means that it was off: please don't add it without asking the person.

## Readers

A member that isn't in this table is new; ignore it. A missing optional member means "none".
