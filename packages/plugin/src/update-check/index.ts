/**
 * The update check of the OpenCode 1 plugin.
 *
 * OpenCode 1 installs a plugin once and keeps using that copy. Shortly after
 * the start, this code asks the npm registry for a newer version of our package
 * and writes that exact version into the user's OpenCode settings. OpenCode
 * installs it at its next start. Nothing here touches OpenCode's package folders.
 */

import { join } from "node:path";
import {
    AUTO_UPDATE_CHECK_STATE_FILENAME,
    type AutoUpdateCheckState,
    isUpdaterPinnedSpec,
    readAutoUpdateCheckState,
} from "../shared/auto-update-provenance";
import { log } from "../shared/logger";
import { compareVersions, isStrictVersion } from "../shared/semver";
import { inRootAsyncContext } from "../shared/sqlite";
import { writeStorageFileAtomicSync } from "../shared/storage-permissions";
import { type ConfiguredPlugin, readSideSettings, type SideSettings } from "./configured-plugin";
import { PACKAGE_NAME, runningPackageVersion } from "./plugin-package";
import { fetchPublishedVersion, releaseChannel } from "./published-version";
import { changeConfiguredVersion, type EntryChange } from "./settings-change";

const START_DELAY_MS = 5_000;
const CHECK_INTERVAL_MS = 60 * 60 * 1000;

interface Toast {
    title: string;
    message: string;
    variant: "info" | "success" | "warning" | "error";
    duration: number;
}

/** What the check needs from OpenCode's plugin input. */
export interface UpdateCheckHost {
    directory: string;
    worktree?: string;
    client: unknown;
}

export interface UpdateCheckOptions {
    /** False: no timer, no request, no message. */
    enabled: boolean;
    /** Magic Context's data folder, for the time of the last check and the updater's own pin. */
    storageDir: string;
    /** Cancels the waiting check, or everything a running one does. */
    signal: AbortSignal;
    startDelayMs?: number;
}

/**
 * Start one check, a few seconds after the plugin was created. Returns at once,
 * and never throws into the host.
 */
export function startUpdateCheck(host: UpdateCheckHost, options: UpdateCheckOptions): void {
    const { signal } = options;
    if (!options.enabled || signal.aborted) return;
    const timer = inRootAsyncContext(() =>
        setTimeout(() => {
            signal.removeEventListener("abort", cancel);
            runUpdateCheck(host, options).catch((error) => {
                log("[auto-update-checker] WARN: the update check failed", error);
            });
        }, options.startDelayMs ?? START_DELAY_MS),
    );
    const cancel = () => clearTimeout(timer);
    signal.addEventListener("abort", cancel, { once: true });
    timer.unref?.();
}

function showToast(client: unknown, toast: Toast): void {
    // Not every OpenCode client has toasts. A missing one must not stop the check.
    const tui = (
        client as {
            tui?: { showToast?: (input: { body: Toast }) => unknown };
        } | null
    )?.tui;
    if (typeof tui?.showToast !== "function") return;
    try {
        Promise.resolve(tui.showToast({ body: toast })).catch(() => {});
    } catch {
        // A toast is a courtesy; the check goes on without it.
    }
}

function wasCheckedRecently(state: AutoUpdateCheckState | null): boolean {
    if (state?.lastCheckedMs === undefined) return false;
    const age = Date.now() - state.lastCheckedMs;
    // A time in the future comes from a clock that was wrong, so it says nothing.
    return age >= 0 && age < CHECK_INTERVAL_MS;
}

/** Change some fields of the state file and keep the others. */
function updateState(path: string, change: AutoUpdateCheckState): void {
    try {
        const state = { ...readAutoUpdateCheckState(path), ...change };
        writeStorageFileAtomicSync(path, `${JSON.stringify(state)}\n`);
    } catch (error) {
        log(`[auto-update-checker] WARN: could not write ${path}`, error);
    }
}

/**
 * - `updatable`: no version, or a version that this updater wrote.
 * - `person`: an exact version that a person chose.
 * - `other`: a tag, a range or `@latest`.
 */
type EntryKind = "updatable" | "person" | "other";

function entryKind(plugin: ConfiguredPlugin, state: AutoUpdateCheckState | null): EntryKind {
    if (plugin.entry === PACKAGE_NAME) return "updatable";
    if (!plugin.pinnedVersion || !isStrictVersion(plugin.pinnedVersion)) return "other";
    return isUpdaterPinnedSpec(state, plugin.entry) ? "updatable" : "person";
}

interface Settings {
    server: SideSettings;
    tui: SideSettings;
}

function readSettings(host: UpdateCheckHost, quiet: boolean): Settings {
    const options = { worktree: host.worktree, quiet };
    return {
        server: readSideSettings(host.directory, "server", options),
        tui: readSideSettings(host.directory, "tui", options),
    };
}

/** The entries that must change to name `latest`. Null when one names a newer version. */
function neededChanges(settings: Settings, latest: string): EntryChange[] | null {
    const changes: EntryChange[] = [];
    for (const side of ["server", "tui"] as const) {
        const plugin = settings[side].configured;
        if (!plugin) continue;
        const order = plugin.pinnedVersion ? compareVersions(latest, plugin.pinnedVersion) : 1;
        if (order === null || order < 0) return null;
        if (order > 0) changes.push({ side, configPath: plugin.configPath, from: plugin.entry });
    }
    return changes;
}

/** One whole check. Started by {@link startUpdateCheck}; exported for tests. */
export async function runUpdateCheck(
    host: UpdateCheckHost,
    options: Pick<UpdateCheckOptions, "storageDir" | "signal"> & { commandTimeoutMs?: number },
): Promise<void> {
    const { signal } = options;
    const toast = (message: Toast) => showToast(host.client, message);
    const statePath = join(options.storageDir, AUTO_UPDATE_CHECK_STATE_FILENAME);
    const state = readAutoUpdateCheckState(statePath);
    if (wasCheckedRecently(state)) {
        log("[auto-update-checker] skipping: the last check was less than an hour ago");
        return;
    }
    // Written before the work, so that other instances stay quiet meanwhile.
    updateState(statePath, { lastCheckedMs: Date.now() });

    const settings = readSettings(host, false);
    if (settings.server.checkout) {
        const { version, configPath } = settings.server.checkout;
        toast({
            title: `Magic Context ${version} (dev)`,
            message: "Running in local development mode.",
            variant: "info",
            duration: 3000,
        });
        log(
            `[auto-update-checker] ${configPath} loads the plugin from a local folder; no update check`,
        );
        return;
    }

    const plugin = settings.server.configured;
    const kind = plugin && entryKind(plugin, state);
    const pinned = kind === "other" ? null : (plugin?.pinnedVersion ?? null);
    const running = runningPackageVersion() ?? pinned;
    toast({
        title: `Magic Context ${running ?? "unknown"}`,
        message: "Magic Context is active.",
        variant: "info",
        duration: 3000,
    });

    if (!plugin) {
        log("[auto-update-checker] no plugin entry in the OpenCode settings; nothing to update");
        return;
    }
    if (kind === "other") {
        log(
            plugin.entry === `${PACKAGE_NAME}@latest`
                ? "[auto-update-checker] Explicit @latest leaves the active package unpinned; OpenCode may delete it mid-session."
                : `[auto-update-checker] ${plugin.entry} is a tag or a range; leaving it alone`,
        );
        return;
    }
    if (!running) {
        log("[auto-update-checker] the running version is unknown; nothing to compare");
        return;
    }

    // The server and the sidebar must run the same version, so an entry that may
    // not change on one side also holds the other side.
    const tuiKind = settings.tui.checkout
        ? "other"
        : settings.tui.configured && entryKind(settings.tui.configured, state);
    if (tuiKind && tuiKind !== kind && (kind === "updatable" || tuiKind === "updatable")) {
        log(
            "[auto-update-checker] only one of the server and TUI entries may be updated; leaving both alone",
        );
        return;
    }

    const latest = await fetchPublishedVersion(releaseChannel(pinned ?? running), { signal });
    if (signal.aborted) {
        log("[auto-update-checker] cancelled while asking the registry");
        return;
    }
    if (!latest) {
        toast({
            title: "Magic Context update check failed",
            message: `Could not check npm for ${PACKAGE_NAME} updates. Continuing with the cached version.`,
            variant: "warning",
            duration: 8000,
        });
        log("[auto-update-checker] WARN: the registry gave no version");
        return;
    }

    // Read again: the copy on disk may have been replaced during the request.
    const current = runningPackageVersion() ?? running;
    const order = compareVersions(latest, current);
    if (order === null || order <= 0) {
        log(`[auto-update-checker] ${latest} is not newer than the running ${current}`);
        return;
    }

    const changes = neededChanges(settings, latest);
    if (!changes) {
        log(`[auto-update-checker] the settings already name a newer version than ${latest}`);
        return;
    }
    if (changes.length === 0) {
        log(`[auto-update-checker] the settings already name ${latest}; OpenCode needs a restart`);
        return;
    }
    if (kind === "person") {
        toast({
            title: `Magic Context ${latest}`,
            message: `v${latest} available. This version was pinned by you; update your OpenCode plugin config to upgrade.`,
            variant: "info",
            duration: 8000,
        });
        log("[auto-update-checker] Version was pinned by you; skipping auto-update");
        return;
    }
    if (pinned) {
        log("[auto-update-checker] Version was pinned by the updater; continuing auto-update");
    }

    if (JSON.stringify(readSettings(host, true)) !== JSON.stringify(settings)) {
        log("[auto-update-checker] the settings changed during the check; leaving them alone");
        return;
    }
    const result = await changeConfiguredVersion(changes, latest, {
        signal,
        commandTimeoutMs: options.commandTimeoutMs,
        isInEffect: (entry) => {
            const now = readSettings(host, true);
            return changes.every(({ side }) => now[side].configured?.entry === entry);
        },
    });
    if (result.ok) {
        updateState(statePath, {
            updaterPinnedSpec: `${PACKAGE_NAME}@${latest}`,
            updaterPinnedAt: Date.now(),
        });
        log(`[auto-update-checker] the settings now name ${latest} instead of ${current}`);
    } else {
        log(`[auto-update-checker] WARN: could not update to ${latest}: ${result.reason}`);
    }
    if (signal.aborted) return;
    toast(
        result.ok
            ? {
                  title: "Magic Context Update Ready",
                  message: `v${current} → v${latest}\nRestart OpenCode to apply.`,
                  variant: "success",
                  duration: 8000,
              }
            : {
                  title: `Magic Context ${latest}`,
                  message: `v${latest} available, but auto-update failed to update both plugin configs.`,
                  variant: "error",
                  duration: 8000,
              },
    );
}
