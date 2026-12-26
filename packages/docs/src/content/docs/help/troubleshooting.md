---
title: Troubleshooting
description: Common failure modes and how to fix them, organized by symptom.
---

Start with the doctor command — it covers most common issues automatically:

```bash
npx @cortexkit/magic-context@latest doctor
```

Add `--force` to auto-fix what it can. Add `--issue` to generate a sanitized bug report.

To list the available checks and repairs without running them, use `npx @cortexkit/magic-context@latest doctor --help`. Each subcommand has its own help; for example, `npx @cortexkit/magic-context@latest doctor store init --help` explains when the command creates a database, and `npx @cortexkit/magic-context@latest doctor --prune-discovery --help` explains which connection records it can remove.

A mistyped or unknown option stops the command before any checks or repairs run. The error names the option and points you to the command's help. For example, `doctor repair-db --dry-rnu` stops without starting a repair; `repair-db` does not have a dry-run option.

---

## Plugin not loading

**Symptom:** The TUI sidebar doesn't appear in OpenCode, `/ctx-status` returns an unknown command, or the Pi/OMP footer shows no Magic Context status.

**Fix — try in order:**

1. **Restart the harness.** After installation, restart OpenCode or Pi; in OMP, restart or run `/reload-plugins`.

2. **Run doctor.** Doctor verifies the plugin entry in your config, checks for version mismatches, and confirms the plugin package is present:
   ```bash
   npx @cortexkit/magic-context@latest doctor --force
   ```
   `--force` clears stale npm plugin caches that sometimes prevent the latest version from loading. On OpenCode 2, update the plugin as described in [Updating Magic Context on OpenCode 2](/getting-started/opencode-2/#updating-magic-context-on-opencode-2).

3. **Check for version pin conflicts.** If your `opencode.json` or npm config pins the plugin to an older version, the new package may not load. Remove explicit version pins and let `@latest` resolve.

4. **`.npmrc` `min-release-age` setting.** Some `.npmrc` configurations set a minimum release age before packages are treated as stable. If you have `prefer-stable` or `min-release-age` set, the latest Magic Context release may not be available to `npx`. Try running `npx --yes @cortexkit/magic-context@latest setup` to bypass the cache, or clear npm's download cache with `npm cache clean --force`.

---

## Doctor finds more than one installation

The doctor reports every detected OpenCode installation in a table with an `[active]` marker, path, version, and source. The first entry is the active path (PATH is checked first). If both harnesses are installed, use `--harness opencode` or `--harness pi` to select which doctor to run without a prompt.

```bash
npx @cortexkit/magic-context@latest doctor --harness opencode
```

---

## Merge split project identities

Use this when a single project directory has memories or sessions split between a `dir:` identity and a `git:` identity, or two historical Git roots. Nothing merges automatically, including `doctor --fix`.

```bash
# List observed splits and suggested source → target pairs
npx @cortexkit/magic-context@latest doctor merge-identities

# Read-only preview: review the identities and counts before confirming
npx @cortexkit/magic-context@latest doctor merge-identities \
  --from <source-id> --to <target-id>

# Close OpenCode, Pi, OpenCode 2 and ck-mc first, then confirm
npx @cortexkit/magic-context@latest doctor merge-identities \
  --from <source-id> --to <target-id> --apply
```

Prefer merging `dir:` into `git:`. For two Git roots, the suggestion uses the current resolver's lexicographically smallest root. The command refuses unknown or identical identities, different directories for two Git identities, and different workspace memberships (naming both workspaces). A target must resolve for an observed directory on this machine unless you explicitly use `--force`; that flag does not bypass the other safety checks.

**After a history rewrite.** Rewriting a repository's history so that its root commit changes gives the repository a new identity, `git:<new root>`, while its memories stay under `git:<old root>`. Close OpenCode, Pi, OpenCode 2 and ck-mc and run `doctor merge-identities --from git:<old root> --to git:<new root>` (preview, then `--apply`); you don't need to open a session first. A target that owns no data is normally refused, but here it is accepted when every existing folder recorded for the old root resolves to the new root right now, and the preview names those folders. It is refused if any of those folders still resolves elsewhere (for example a second clone you have not rewritten, or a worktree still on the old history), if none of them exists, or if git cannot read a folder's root without fetching. The check runs again just before `--apply` writes.

The preview lists rows per table, duplicate memory IDs to collapse and potential conflicts to retain for review. Memories with the same category and normalized hash collapse into the target, retaining a superseded source audit row and file references. If a colliding hash contains different normalized text, both memories survive: the source gets a disambiguated hash and retains its original hash in metadata. Distinct memories in an overlapping category stay intact and receive `metadata_json.identity_merge_review`; this conservative marker is not a claim that the contents contradict each other. Notes keep their delivery state. Workspace aliases collapse or transfer. Dreamer retains run history, unions processed windows, deduplicates queued reasons, keeps successful progress and uses the target schedule to recompute the next due time. The earliest open broad-verification cycle remains open so completed checks are not repeated.

Before writing, the command checks host liveness and uses `lsof` to check database holders; an unavailable check refuses rather than assuming safety. It also checks that the backup volume has enough free space for the database bundle and identity sidecars, with a 10% safety margin. Keep all hosts closed throughout the operation. By default it prints a private backup directory beside `context.db`; use `--backup-root <absolute-dir>` to put the backup under another directory or volume (created with owner-only permissions when missing). It copies the database and any WAL/SHM files, and saves identity sidecars. **Save and run both printed restore commands with hosts closed** to restore the database/WAL and the sidecars together. Never copy a database backup over an open database.

After a successful merge, the command prints the backup path and total size. Keep it until you have confirmed the merge; it is safe to delete afterward. The command never deletes backups automatically.

The merge uses one immediate transaction, bumps the target memory epoch and updates sidecars only after commit. Repeating a successful merge has no further database mutations. Git indexes move with their existing embeddings; sweep leases reset so the next host can rebuild derived state. Existing memory embeddings remain valid because content does not change; FTS indexes follow the normal update triggers. On colliding generated caches/configuration, the target wins.

This repairs **context.db only**, without schema migrations. A project managed by the Rust module is refused by name: its data lives in the module store, and merging it will be possible once the single-store migration lands. The older `merge-identity --dry-run` / `--yes` spellings remain aliases for preview / apply.

---

## Storage unavailable / schema fence error

**Symptom:** After downgrading the plugin, you see a message like "schema fence: database was written by a newer version" or "Magic Context disabled itself — storage unavailable." Magic Context refuses to start.

**Why it happens:** The shared database has been migrated to a newer schema by a higher version of the plugin. Older plugin versions cannot safely open a database created by a newer one, so they fail closed (fail-safe).

**Fix:** Upgrade the plugin back to the version that last wrote the database (or a newer one):
```bash
npx @cortexkit/magic-context@latest setup
```

If you need to downgrade intentionally, run `doctor --force` afterward — it will report whether the schema is compatible. If not, the only option is to delete the database (`~/.local/share/cortexkit/magic-context/context.db`) and start fresh. **This deletes all memories and compartments** — back up first if you want to preserve anything.

### Running OpenCode 1 and OpenCode 2 side by side

Both hosts open the same `context.db`, but each keeps its own cached copy of the plugin: OpenCode 1 under `~/.cache/opencode/packages/`, OpenCode 2 under `~/.cache/opencode/npm/`. Neither host replaces a cached `@latest` install on its own. When the two copies differ, the newer one migrates the database on its first start and the older host then fails closed on every prompt.

`doctor` reads the version and schema fence of each cached copy, compares them with the newest migration in `context.db`, and names any cache directory that is behind. To bring that host up to date:

- **OpenCode 2:** follow [Updating Magic Context on OpenCode 2](/getting-started/opencode-2/#updating-magic-context-on-opencode-2).
- **OpenCode 1:** quit OpenCode 1 and delete the cache directory doctor names (for example `~/.cache/opencode/packages/@cortexkit/opencode-magic-context@latest`). OpenCode 1 installs the current release on its next start.

After each Magic Context release, update both hosts before using either one, so neither is left behind the database.

### Claude rejects a turn: conversation must end with a user message (OpenCode 1)

**The error:** On OpenCode 1, Anthropic sometimes refuses a turn with: “This model does not support assistant message prefill. The conversation must end with a user message.” It happens more often when background subagents or other tools post notices into a session.

**The cause:** OpenCode 1 has a race in its own step loop. Each step reads the history before it creates its reply. A message saved between those events, such as a background-task notice, sorts before the reply. The next request can then end on the model's own reply instead of a user message. This also happens with no plugins installed; Magic Context doesn't cause it and doesn't change the order.

**The fix:** Use OpenCode 2. It holds messages posted mid-step until the step ends and orders history by sequence, so this can't happen there. On OpenCode 1, send the next message to continue.

---

## Historian failures

**Symptom:** You see a recurring warning about the historian failing, or the historian progress in `/ctx-status` shows repeated retries.

**Why it happens:** The historian runs as a background agent with model selection separate from the main coding model. Transient provider failures can retry, but an unavailable primary model and unavailable configured fallbacks prevent new compartments.

**Fix:**

1. Check the harness-specific model in `magic-context.jsonc`: `historian.opencode.model` for OpenCode or `historian.pi.model` for Pi.
2. Run `doctor` to inspect the active configuration and reported provider errors.
3. Add ordered alternatives under the matching harness block's `fallback_models`. A configured historian uses only its primary and that list. Exhaustion reports failure; the active session model is never appended. Without a historian model, OpenCode inherits the session model, while Pi and Oh My Pi do not summarize.
4. If runs succeed but compartments are confusing, choose a stronger historian model. Summary quality comes from the historian model, not the main model. See [Historian → Choose the historian model](/concepts/historian/#choose-the-historian-model).

### A summary model is skipped because its window is too small

Every summary request carries instructions that are longer than a very small context window can hold. If your historian model can't hold them and `fallback_models` names another model, Magic Context skips the small model and the next one in the list writes the summary. A notice names the skipped model, the reason and the model that is tried next. It appears once per model until the host restarts, in the same place as the notice about free models below.

To avoid the skip, set a historian model with a larger context window.

---

## Free models refuse background work (OpenCode Zen)

**Symptom:** Magic Context tells you that a model such as `opencode/deepseek-v4.1-flash-free` refuses its background work on the free tier, or summaries and nightly tasks run on a fallback model you didn't expect to pay for.

**Why it happens:** OpenCode Zen's free models accept ordinary OpenCode chats but refuse Magic Context's background runs (historian summaries, `/ctx-recomp` and dreamer tasks) with a free usage limit error. Pi and Oh My Pi get a different refusal for the same models: Zen's free tier only serves requests made from within OpenCode. Magic Context then moves on to the next model in that chain, or stops the run if none is left.

**Fix:** In `magic-context.jsonc`, choose a model outside Zen's free tier for summaries and nightly tasks, and leave the free model out of their `fallback_models`:

```jsonc
{
  "historian": { "opencode": { "model": "provider/model" } },
  "dreamer": { "opencode": { "model": "provider/model" } }
}
```

On Pi the keys are `historian.pi.model` and `dreamer.pi.model`; on Oh My Pi, `historian.omp.model` and `dreamer.omp.model`. A task override under `dreamer.<harness>.tasks.<task>.model` replaces the dreamer model for that task.

The notice appears once per model until the host restarts: as a toast on OpenCode 1, as a dialog in the OpenCode 2 terminal, and as a warning on Pi and Oh My Pi. OpenCode 2 Desktop and headless servers have no place to show it, so there it is only in the plugin log, and `doctor --issue` includes that log line.

---

## `/compact` doesn't shrink the next request in OpenCode 2

Starting with OpenCode 2.3.1, OpenCode can prepare a compaction after a high-usage reply. If `/compact` uses that prepared answer, Magic Context keeps your history, but the next request doesn't get smaller.

From the affected project, run:

```bash
npx @cortexkit/magic-context@latest doctor --fix
```

This sets `compaction.background` to `false` in your OpenCode config. You don't need to restart OpenCode for this setting. If doctor names a config it couldn't change, set `compaction.background` to `false` there too.

---

## Context stuck high

**Symptom:** Context usage stays near or above the execution threshold even after several turns. Historian seems to be running but the percentage doesn't drop.

**Fix — try in order:**

1. **Check `/ctx-status`.** Separate compartment history, protected recent work, queued drops, and reclaimable tool output. A historian run only shrinks settled conversation; its compartments remain in the prompt.

2. **Let eligible reclaim land.** Queued `ctx_reduce` work and automatic age-based reclaim apply on a pass that is already rebuilding the cache. Automatic reclaim never starts that rewrite by itself.

3. **Force a flush only when needed.** `/ctx-flush` explicitly applies queued operations. It invalidates the current cached prefix, so use it when immediate space matters more than preserving that cache.

4. **Rebuild compartments only if state is wrong.** `/ctx-recomp` rebuilds compartments from raw history. A long session can require several historian calls.

5. **Check the relevant budget.** `history_budget_percentage` controls retained compartment history, while `protected_tokens` controls recent token mass protected from normal reclaim. Use the [generated configuration reference](/reference/configuration/#context-management) for exact defaults and ranges.

The [worked percentage example](/concepts/context-reduction/#where-a-pass-lands) explains why crossing a threshold does not imply a target landing size.

---

## A gateway refuses large requests below the model's window

**Symptom:** a gateway or proxy refuses a request that fits the model's window, with an error such as "This request adds about 355,000 new tokens to the session at once (limit 350,000 per request)" or "This session was inactive for more than 4 hours and is too large to resume". Such gateways limit how many new, uncached tokens one request may carry. That limit is separate from the model's context window.

**What Magic Context does:** it recognizes this refusal, reduces the request and retries. From then on it treats the reported limit as that model's input limit for the session.

**Avoid the first refusal:** set an absolute threshold for that model below the gateway's limit, so Magic Context summarizes and reduces the session before a request can reach it:

```jsonc
{
  "execute_threshold_tokens": {
    "my-gateway/my-model": 300000
  }
}
```

The key is the model as `provider/model`. Leave a margin under the gateway's limit, because a resumed or rebuilt prompt counts in full. A lower threshold also means earlier summaries in every session on that model. See [`execute_threshold_tokens`](/reference/configuration/#context-management) for the range and how it combines with `execute_threshold_percentage`.

---

## Desktop app: first-launch network request

**Symptom:** On first launch, the Magic Context Desktop app makes a network request or seems slow to start.

**Why it happens:** The local embedding model (`Xenova/all-MiniLM-L6-v2`, ~90 MB) is downloaded on first use when `embedding.provider` is `"local"` (the default). This is a one-time download; subsequent launches use the cached model at `~/.local/share/cortexkit/magic-context/models/`.

**Fix:** If you want to avoid this download, set `embedding.provider: "off"` in your config (full-text search still works) or point it at a remote endpoint. See the [configuration reference](/reference/configuration/) for embedding options.

---

## Desktop app: blank window on Linux / WSL2

**Symptom:** The Magic Context Desktop app opens to a blank window (only the top menu, no content), often with `Could not create default EGL display: EGL_BAD_PARAMETER` in the terminal. Most common on non-Ubuntu Linux distributions and under WSL2.

**Why it happens:** The app's embedded WebView (WebKitGTK) cannot create a graphics surface against your host's driver stack. The bundled WebKitGTK is built for one environment and does not always match another distribution's Mesa/driver versions. Environment-variable workarounds (`WEBKIT_DISABLE_DMABUF_RENDERER=1`, etc.) usually do not help for this class.

**Fix:** Run the dashboard in **browser mode** instead of as a desktop window. The same binary, started with `--serve`, runs a local web server you open in your normal browser, so no embedded WebView is created:

```sh
magic-context-dashboard --serve
```

It prints a URL with a one-time token; open it in your browser (under WSL2, open it in your Windows browser via `localhost`). See [Browser mode (`--serve`)](/reference/dashboard/#browser-mode---serve) for per-OS invocations and options.

A native package using your system's own WebKitGTK (the `.deb` or `.rpm` rather than the `.AppImage`) can also resolve it on some distributions.

---

## Filing a bug report

Run:
```bash
npx @cortexkit/magic-context@latest doctor --issue
```

This auto-bundles redacted logs, config (with secrets stripped), and diagnostic output into a ready-to-file report. Paste the output into a GitHub issue at [github.com/cortexkit/magic-context](https://github.com/cortexkit/magic-context/issues).

The log is `$TMPDIR/<harness>/magic-context/magic-context.log`, where `<harness>` is `opencode`, `opencode2`, `pi` or `omp`. If another account on the same Linux computer already owns that folder, your log is in `~/.local/share/cortexkit/magic-context/logs/<harness>/` instead. `doctor` finds both.
