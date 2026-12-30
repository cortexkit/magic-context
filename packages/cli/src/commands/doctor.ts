/**
 * Unified `doctor` command.
 *
 * Dispatches to the per-harness doctor based on `--harness` or auto-detection.
 * Supports shared diagnostic flags and dispatches harness-specific repairs.
 *
 * `--clear` is special: it presents an interactive picker that lets the user
 * choose which caches to clear across all installed harnesses. It does NOT
 * dispatch through the per-harness flows because the goal is a single "what
 * do I want to nuke?" prompt rather than two separate flows.
 */
import { rmSync } from "node:fs";
import { join } from "node:path";
import { getMagicContextStorageDir } from "@magic-context/core/shared/data-path";
import { getInstalledAdapters } from "../adapters";
import type { HarnessAdapter, PluginCacheClearResult } from "../adapters/types";
import { checkCacheClearPath, describeCacheClearRefusal } from "../lib/cache-clear-path";
import {
    openExistingContextDatabase,
    openExistingContextDatabaseForMutation,
} from "../lib/database-access";
import { resolveAdaptersForCommand } from "../lib/harness-select";
import { leavesToCortexKit } from "../lib/own-app-state";
import { confirm, intro, log, outro, selectMany, spinner } from "../lib/prompts";
import { describeSharedStorageFolder } from "../lib/shared-storage-folder";
import {
    hasV22Command,
    runV22BackfillCommands,
    type V22BackfillCommandArgs,
} from "../lib/v22-backfill-commands";
import { repairMigratedOmpHistoryLabels } from "./doctor-harness-relabel";
import { diagnoseIdentitySplits } from "./doctor-identity-splits";
import { runDoctor as runOmpDoctor } from "./doctor-omp";
import { runDoctor as runOpenCodeDoctor } from "./doctor-opencode";
import { doctor as runPiDoctor } from "./doctor-pi";

export interface RunDoctorOptions extends V22BackfillCommandArgs {
    force?: boolean;
    fix?: boolean;
    issue?: boolean;
    report?: string;
    clear?: boolean;
    /** Print every row of long listings instead of a capped summary. */
    verbose?: boolean;
    argv?: string[];
}

export async function runDoctor(options: RunDoctorOptions): Promise<number> {
    if (options.clear) return runClear();

    const argv = options.argv ?? [];
    const selected = await resolveAdaptersForCommand(argv, {
        allowMulti: true,
        verb: "diagnose",
    });

    if (selected.length === 0) {
        log.warn("No harness selected.");
        return 0;
    }
    // Before everything below: each step may write to settings or the database.
    const adapters = selected.filter(({ kind }) => !leavesToCortexKit(kind, log.info));
    if (adapters.length === 0) return 0;

    // The v22 backfill commands operate on the SHARED cortexkit DB (harness-
    // agnostic — there is no per-harness shard for backfill state). Run them
    // exactly ONCE here, not once per adapter: dispatching to both an OpenCode
    // and a Pi adapter would run the same rekey/retry/check against the same
    // physical DB twice, producing confusing doubled output (e.g. the second
    // pass reports "Re-keyed 0 row(s)" because the first already moved them).
    if (hasV22Command(options)) {
        let v22Db: ReturnType<typeof openExistingContextDatabase> = null;
        const result = await runV22BackfillCommands(
            {
                name: "Magic Context",
                openDatabase: (readonly = true) => {
                    const dbPath = join(getMagicContextStorageDir(), "context.db");
                    v22Db = readonly
                        ? openExistingContextDatabase(dbPath, { readonly: true })
                        : openExistingContextDatabaseForMutation(dbPath);
                    return v22Db;
                },
                closeDatabase: () => {
                    v22Db?.close();
                    v22Db = null;
                },
                log,
            },
            options,
        );
        if (result.handled) return result.exitCode;
    }

    try {
        const open = describeSharedStorageFolder(getMagicContextStorageDir());
        if (open) log.warn(open);
    } catch (error) {
        log.warn(
            `Data folder check unavailable: ${error instanceof Error ? error.message : String(error)}`,
        );
    }

    try {
        for (const line of diagnoseIdentitySplits()) log.warn(line);
    } catch (error) {
        log.warn(
            `Identity split check unavailable: ${error instanceof Error ? error.message : String(error)}`,
        );
    }

    // Reconcile interrupted cross-harness session migrations. The journal lives
    // in the SHARED cortexkit DB (harness-agnostic), so this runs exactly once
    // per doctor invocation — dispatching per adapter would reconcile the same
    // physical database repeatedly. The sweep is phase-based and idempotent; a
    // missing/out-of-range database simply has nothing to reconcile.
    const { sweepPendingMigrations, formatMigrationSweepLines } = await import("./migrate");
    const sweepDbPath = join(getMagicContextStorageDir(), "context.db");
    let sweepDb: ReturnType<typeof openExistingContextDatabaseForMutation> = null;
    try {
        sweepDb = openExistingContextDatabaseForMutation(sweepDbPath);
    } catch {
        // Fence refusals (database newer or older than this CLI supports) and
        // missing databases leave nothing to sweep; the per-harness doctors
        // below report the underlying database condition.
    }
    if (sweepDb !== null) {
        try {
            const report = sweepPendingMigrations(sweepDb);
            for (const line of formatMigrationSweepLines(report)) {
                if (line.startsWith("LOST")) log.error(line);
                else log.info(line);
            }
        } catch (error) {
            // A genuine reconciliation failure (e.g. an unreadable stage file)
            // should be visible, but must not abort the whole doctor run.
            log.warn(
                `Session-migration recovery sweep failed: ${
                    error instanceof Error ? error.message : String(error)
                }`,
            );
        }
        try {
            repairMigratedOmpHistoryLabels({
                db: sweepDb,
                fix: Boolean(options.fix || options.force),
                warn: log.warn,
                info: log.info,
            });
        } catch (error) {
            log.warn(
                `Could not check the history labels of chats migrated to Oh My Pi: ${
                    error instanceof Error ? error.message : String(error)
                }`,
            );
        } finally {
            sweepDb.close();
        }
    }

    let anyFailure = false;
    for (const adapter of adapters) {
        log.step(`Running doctor for ${adapter.displayName}…`);
        const code = await dispatchDoctor(adapter, options);
        if (code !== 0) anyFailure = true;
    }
    return anyFailure ? 1 : 0;
}

export async function dispatchDoctor(
    adapter: Pick<HarnessAdapter, "kind">,
    options: RunDoctorOptions,
): Promise<number> {
    switch (adapter.kind) {
        // v22 backfill flags are handled once in runDoctor (shared DB), so the
        // per-harness doctors below are NOT forwarded them — that's what
        // prevented the doubled-output bug when both harnesses are installed.
        case "opencode": {
            return runOpenCodeDoctor({
                force: options.force,
                fix: options.fix,
                issue: options.issue,
                report: options.report,
                verbose: options.verbose,
            });
        }
        case "pi": {
            const piArgs: string[] = [];
            if (options.force) piArgs.push("--force");
            if (options.fix) piArgs.push("--fix");
            if (options.issue) piArgs.push("--issue");
            if (options.report) piArgs.push("--report", options.report);
            return runPiDoctor(piArgs);
        }
        case "omp":
            return runOmpDoctor({
                force: options.force,
                fix: options.fix,
                issue: options.issue,
                report: options.report,
            });
    }
}

/**
 * Interactive cache-clear flow. Presents one combined picker showing
 * cleanable caches across every installed harness with their current
 * sizes; the user selects which to clear.
 */
async function runClear(): Promise<number> {
    intro("Magic Context — Clear caches");

    const installed = getInstalledAdapters();
    if (installed.length === 0) {
        log.warn("No installed harnesses detected. Nothing to clear.");
        outro("Done.");
        return 0;
    }

    const items: {
        adapter: HarnessAdapter;
        path: string;
        cacheRoot: string;
        sizeBytes: number;
        label?: string;
        clear?: () => PluginCacheClearResult;
    }[] = [];
    for (const adapter of installed) {
        for (const cache of adapter.getPluginCacheInfo()) {
            if (cache.path && cache.exists) {
                items.push({
                    adapter,
                    path: cache.path,
                    cacheRoot: cache.cacheRoot,
                    sizeBytes: cache.sizeBytes,
                    label: cache.label,
                    clear: cache.clear,
                });
            }
        }
    }

    if (items.length === 0) {
        log.info("No clearable plugin caches found across installed harnesses.");
        outro("Done.");
        return 0;
    }

    const picks = await selectMany(
        "Select caches to clear:",
        items.map((item, idx) => ({
            label: `${item.adapter.displayName}${item.label ? ` (${item.label})` : ""}: ${formatSize(item.sizeBytes)} — ${item.path}`,
            value: String(idx),
        })),
    );

    if (picks.length === 0) {
        log.info("Nothing selected. Done.");
        outro("Done.");
        return 0;
    }

    const confirmed = await confirm(
        `Delete ${picks.length} cache director${picks.length === 1 ? "y" : "ies"}? This is irreversible.`,
        false,
    );
    if (!confirmed) {
        log.info("Cancelled.");
        outro("Done.");
        return 0;
    }

    let failed = 0;
    for (const idxStr of picks) {
        const idx = Number.parseInt(idxStr, 10);
        const item = items[idx];
        if (!item) continue;
        const s = spinner();
        s.start(`Clearing ${item.path}`);
        try {
            const check = checkCacheClearPath(item.cacheRoot, item.path);
            if (!check.allowed) {
                s.stop(`Left in place: ${item.path}`);
                log.warn(describeCacheClearRefusal(item.path, check.reason));
                failed += 1;
                continue;
            }
            if (item.clear) {
                // The adapter's own removal carries its guard (for OpenCode 2,
                // never while OpenCode may be using the slot).
                const result = item.clear();
                if (!result.cleared) {
                    s.stop(`Left in place: ${item.path}`);
                    log.warn(result.reason);
                    failed += 1;
                    continue;
                }
            } else {
                rmSync(check.path, { recursive: true, force: true });
            }
            s.stop(`Cleared ${item.path}`);
        } catch (err) {
            s.stop(`Failed: ${item.path}`);
            log.error((err as Error).message);
            failed += 1;
        }
    }

    outro(failed === 0 ? "Done." : `Done with ${failed} failure(s).`);
    return failed === 0 ? 0 : 1;
}

function formatSize(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
    return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
}
