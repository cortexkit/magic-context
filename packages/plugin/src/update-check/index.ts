/**
 * The update check of the OpenCode 1 plugin.
 *
 * OpenCode 1 installs a plugin once and keeps using that copy. Shortly after
 * the start, this code asks the npm registry for a newer version of our package.
 * It lets OpenCode's own command install that version, and only then writes the
 * exact version into the user's OpenCode settings. OpenCode loads it at its next
 * start. When the install fails, the settings still name the version that works.
 *
 * OpenCode takes a half-filled package folder as installed. So after an install
 * that failed or was interrupted, the folder of that one version is removed. No
 * other package folder is touched.
 */

import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import {
    AUTO_UPDATE_CHECK_STATE_FILENAME,
    type AutoUpdateCheckState,
    isUpdaterPinnedSpec,
    readAutoUpdateCheckState,
    type WrittenEntry,
} from "../shared/auto-update-provenance";
import { log } from "../shared/logger";
import { compareVersions, isStrictVersion } from "../shared/semver";
import { inRootAsyncContext } from "../shared/sqlite";
import { writeStorageFileAtomicSync } from "../shared/storage-permissions";
import { type ConfiguredPlugin, readSideSettings, type SideSettings } from "./configured-plugin";
import { cleanUpInstall, INSTALL_LIMIT_MS, installVersion, isInstalled } from "./install-version";
import { findOpenCodeProgram } from "./opencode-program";
import { ownEntry, parsePluginList } from "./plugin-list";
import { PACKAGE_NAME, runningPackageVersion } from "./plugin-package";
import { fetchPublishedVersion, releaseChannel } from "./published-version";
import {
    changeConfiguredVersion,
    type EntryChange,
    findObstacle,
    settingsFileKey,
} from "./settings-change";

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
    /** Magic Context's data folder, for the state file of the update check. */
    storageDir: string;
    /** Cancels the waiting check, or everything a running one does. */
    signal: AbortSignal;
    startDelayMs?: number;
}

/**
 * Start one check, a few seconds after the plugin was created. Never throws into
 * the host. The promise resolves once nothing of the check is left to wait for,
 * also after a cancel.
 */
export function startUpdateCheck(
    host: UpdateCheckHost,
    options: UpdateCheckOptions,
): Promise<void> {
    const { signal } = options;
    if (!options.enabled || signal.aborted) return Promise.resolve();
    return new Promise((resolve) => {
        const timer = inRootAsyncContext(() =>
            setTimeout(() => {
                signal.removeEventListener("abort", cancel);
                runUpdateCheck(host, options)
                    .catch((error) => {
                        log("[auto-update-checker] WARN: the update check failed", error);
                    })
                    .finally(resolve);
            }, options.startDelayMs ?? START_DELAY_MS),
        );
        const cancel = () => {
            clearTimeout(timer);
            resolve();
        };
        signal.addEventListener("abort", cancel, { once: true });
        timer.unref?.();
    });
}

function showToast(client: unknown, toast: Toast): void {
    // Not every OpenCode client has toasts. A missing one must not stop the check.
    const tui = (
        client as {
            tui?: { showToast?: (input: { body: Toast }) => unknown };
        } | null
    )?.tui;
    try {
        Promise.resolve(tui?.showToast?.({ body: toast })).catch(() => {});
    } catch {
        // A toast is a courtesy; the check goes on without it.
    }
}

/** Whether less than `limitMs` have passed since `time`. */
function isWithin(limitMs: number, time: number): boolean {
    const age = Date.now() - time;
    // A time in the future comes from a clock that was wrong, so it says nothing.
    return age >= 0 && age < limitMs;
}

/** The state file. Every change starts from the file as it is now, because other processes write it too. */
class StateFile {
    constructor(private readonly path: string) {}

    read(): AutoUpdateCheckState {
        return readAutoUpdateCheckState(this.path) ?? {};
    }

    /** Throws when the file cannot be written. */
    change(change: (state: AutoUpdateCheckState) => AutoUpdateCheckState): AutoUpdateCheckState {
        const state = this.read();
        const next = { ...state, ...change(state) };
        writeStorageFileAtomicSync(this.path, `${JSON.stringify(next)}\n`);
        return next;
    }

    changeNotes(changes: Record<string, WrittenEntry | undefined>): void {
        this.change((state) => {
            const settingsFiles = { ...state.settingsFiles };
            for (const [file, note] of Object.entries(changes)) {
                if (note) settingsFiles[file] = note;
                else delete settingsFiles[file];
            }
            return { settingsFiles };
        });
    }
}

/**
 * The note about a settings file after an earlier process may have stopped
 * between the note and the change of the file: only the entry that the file has
 * stays. Undefined when there is nothing to remember, or the file is gone.
 */
function settledNote(file: string, note: WrittenEntry): WrittenEntry | undefined {
    if (!existsSync(file)) return undefined;
    const { written, former } = note;
    if (former === undefined) return note;
    const wasNotChanged = (["server", "tui"] as const).some((side) => {
        try {
            return ownEntry(parsePluginList(readFileSync(file, "utf8"), side))?.spec === former;
        } catch {
            return false;
        }
    });
    if (!wasNotChanged) return { written };
    return former === PACKAGE_NAME ? undefined : { written: former };
}

function settledNotes(state: AutoUpdateCheckState): Record<string, WrittenEntry> | undefined {
    if (!state.settingsFiles) return undefined;
    return Object.fromEntries(
        Object.entries(state.settingsFiles).flatMap(([file, note]) => {
            const settled = settledNote(file, note);
            return settled ? [[file, settled]] : [];
        }),
    );
}

/**
 * - `updatable`: no version, or a version that this updater wrote.
 * - `person`: an exact version that a person chose.
 * - `other`: a tag, a range or `@latest`.
 */
type EntryKind = "updatable" | "person" | "other";

function entryKind(plugin: ConfiguredPlugin, state: AutoUpdateCheckState): EntryKind {
    if (plugin.entry === PACKAGE_NAME) return "updatable";
    if (!plugin.pinnedVersion || !isStrictVersion(plugin.pinnedVersion)) return "other";
    const file = settingsFileKey(plugin.configPath);
    return isUpdaterPinnedSpec(state, plugin.entry, file) ? "updatable" : "person";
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

const settingsMessage = (version: string) =>
    `v${version} is available, but your OpenCode settings could not be changed. Magic Context tries again later.`;

/** One whole check. Started by {@link startUpdateCheck}; exported for tests. */
export async function runUpdateCheck(
    host: UpdateCheckHost,
    options: Pick<UpdateCheckOptions, "storageDir" | "signal"> & { installLimitMs?: number },
): Promise<void> {
    const { signal } = options;
    const toast = (message: Toast) => showToast(host.client, message);
    const stateFile = new StateFile(join(options.storageDir, AUTO_UPDATE_CHECK_STATE_FILENAME));
    if (isWithin(CHECK_INTERVAL_MS, stateFile.read().lastCheckedMs ?? 0)) {
        log("[auto-update-checker] skipping: the last check was less than an hour ago");
        return;
    }
    let state: AutoUpdateCheckState;
    try {
        // Written before the work, so that other instances stay quiet meanwhile.
        state = stateFile.change((former) => ({
            lastCheckedMs: Date.now(),
            settingsFiles: settledNotes(former),
        }));
    } catch (error) {
        // Without it every start would ask the registry, and an entry of ours
        // would later look like the person's own.
        log("[auto-update-checker] WARN: no update check, the state file is not writable", error);
        return;
    }
    if (state.installing) {
        // The command goes on when its OpenCode was killed.
        if (isWithin(INSTALL_LIMIT_MS, state.installing.startedMs)) {
            log("[auto-update-checker] an earlier install may still be running; waiting for it");
            return;
        }
        if (cleanUpInstall(state.installing)) stateFile.change(() => ({ installing: undefined }));
    }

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

    const hold = settings.server.hold ?? settings.tui.hold;
    if (hold) {
        log(`[auto-update-checker] ${hold}; leaving everything alone`);
        return;
    }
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

    /** Show a message about a failed update, unless this version already had one. */
    const report = (message: string) => {
        if (signal.aborted || stateFile.read().reportedVersion === latest) return;
        toast({ title: `Magic Context ${latest}`, message, variant: "warning", duration: 8000 });
        stateFile.change(() => ({ reportedVersion: latest }));
    };

    const settingsWereEdited = (): boolean => {
        if (JSON.stringify(readSettings(host, true)) === JSON.stringify(settings)) return false;
        log("[auto-update-checker] the settings changed during the check; leaving them alone");
        return true;
    };

    if (settingsWereEdited()) return;
    const obstacle = findObstacle(changes, latest);
    if (obstacle) {
        log(`[auto-update-checker] WARN: could not update to ${latest}: ${obstacle}`);
        report(settingsMessage(latest));
        return;
    }
    if (!isInstalled(latest)) {
        const program = findOpenCodeProgram();
        if (!program) {
            log(`[auto-update-checker] ${latest} is available; no opencode program to install it`);
            report(
                `v${latest} is available, but Magic Context found no opencode program to install it with. To update, write this version into your OpenCode settings.`,
            );
            return;
        }
        const installed = await installVersion(program, latest, {
            signal,
            timeoutMs: options.installLimitMs,
            saveNote: (installing) => void stateFile.change(() => ({ installing })),
        });
        if (!installed.ok) {
            log(`[auto-update-checker] WARN: could not install ${latest}: ${installed.reason}`);
            report(
                `v${latest} is available, but it could not be installed. Magic Context tries again later.`,
            );
            return;
        }
    }
    if (signal.aborted) return;
    if (settingsWereEdited()) return;

    const result = changeConfiguredVersion(changes, latest, {
        notes: state.settingsFiles ?? {},
        saveNotes: (notes) => stateFile.changeNotes(notes),
        isInEffect: (entry) => {
            const now = readSettings(host, true);
            return changes.every(({ side }) => now[side].configured?.entry === entry);
        },
    });
    if (!result.ok) {
        log(`[auto-update-checker] WARN: could not update to ${latest}: ${result.reason}`);
        report(settingsMessage(latest));
        return;
    }
    log(`[auto-update-checker] the settings now name ${latest} instead of ${current}`);
    toast({
        title: "Magic Context Update Ready",
        message: `v${current} → v${latest}\nRestart OpenCode to apply.`,
        variant: "success",
        duration: 8000,
    });
}
