import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, lstatSync, mkdtempSync, rmSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import type { UnfinishedInstall } from "../shared/auto-update-provenance";
import { log } from "../shared/logger";
import { isStrictVersion } from "../shared/semver";
import { inRootAsyncContext } from "../shared/sqlite";
import { PACKAGE_NAME } from "./plugin-package";

/** The plugin brings large libraries, and nothing waits for the install. */
export const INSTALL_LIMIT_MS = 10 * 60_000;
const FOLDER_PREFIX = "mc-update-install-";
const temporaryPath = () => resolve(tmpdir(), FOLDER_PREFIX);

/** The settings that OpenCode would read in addition to the ones in its config folder. */
const SETTINGS_VARIABLES = [
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_DIR",
    "OPENCODE_CONFIG_CONTENT",
    "OPENCODE_TUI_CONFIG",
];

export type InstallResult = { ok: true } | { ok: false; reason: string };

export interface InstallOptions {
    signal: AbortSignal;
    timeoutMs?: number;
    /** Keep a note about the running install for later checks; undefined removes it. Throws when that is not possible. */
    saveNote: (note: UnfinishedInstall | undefined) => void;
}

/** The folder in which OpenCode 1 keeps this version of our package (`Npm.add` in its `core/src/npm.ts`). */
function packageFolder(version: string): string {
    const cache = process.env.XDG_CACHE_HOME || join(homedir(), ".cache");
    return join(cache, "opencode", "packages", `${PACKAGE_NAME}@${version}`);
}

/**
 * Whether OpenCode has the whole package. npm writes this file as the last step
 * of an install. OpenCode itself does not look at it: it takes any existing
 * folder as installed, also one that a broken install left half full.
 */
export function isInstalled(version: string): boolean {
    return existsSync(join(packageFolder(version), "node_modules", ".package-lock.json"));
}

/** Whether a path from the state file is a temporary folder that this module made. */
function isOwnTemporaryFolder(folder: string): boolean {
    if (dirname(folder) !== dirname(temporaryPath()) || !basename(folder).startsWith(FOLDER_PREFIX))
        return false;
    const stats = lstatSync(folder, { throwIfNoEntry: false });
    // On Windows everybody has a temporary folder of their own, and there is no user number.
    return stats?.isDirectory() === true && stats.uid === (process.getuid?.() ?? stats.uid);
}

/**
 * Remove what an ended install leaves: its temporary folder, and the package
 * folder of the noted version when the install did not finish. No other package
 * folder is ever touched. False when something could not be removed.
 */
export function cleanUpInstall({ version, folder }: UnfinishedInstall): boolean {
    const remove = (path: string) =>
        // Windows needs some tries, because a scanner can hold a new file open.
        rmSync(path, { recursive: true, force: true, maxRetries: 3 });
    try {
        if (isOwnTemporaryFolder(folder)) remove(folder);
        // The version becomes part of a path, so a damaged note must not lead elsewhere.
        if (isStrictVersion(version) && !isInstalled(version)) remove(packageFolder(version));
        return true;
    } catch (error) {
        log("[auto-update-checker] WARN: could not clean up after an install", error);
        return false;
    }
}

/**
 * End the command and everything it started, at once. There is nothing to wait
 * for: what it leaves is removed anyway. Its progress display catches SIGTERM,
 * so it would go on after a polite request, and a second Ctrl+C can end OpenCode
 * before a second signal is sent.
 */
async function endCommand(child: ChildProcess): Promise<void> {
    // The start failed, and the "error" event follows.
    if (child.pid === undefined) return;
    if (process.platform !== "win32") {
        try {
            // The command leads its own process group; a negative number names the group.
            process.kill(-child.pid, "SIGKILL");
        } catch {
            // It ended in the same moment.
        }
        return;
    }
    // Windows has no process groups; taskkill /T ends the child processes too. A
    // bare name would first be looked for in the current folder, the project.
    const taskkill = join(process.env.SystemRoot ?? "C:\\Windows", "System32", "taskkill.exe");
    await new Promise<void>((resolve) => {
        const killer = spawn(taskkill, ["/PID", String(child.pid), "/T", "/F"], {
            stdio: "ignore",
            windowsHide: true,
        });
        killer.on("error", () => resolve());
        killer.on("exit", () => resolve());
    });
    child.kill();
}

/**
 * Run `opencode plugin <package>@<version> --global --force`, OpenCode's own
 * install command, with `folder` in place of the person's settings folder.
 *
 * The command also writes the version into the settings it sees. It must not
 * find the person's: a stop in the middle, or a file it handles in another way
 * than OpenCode does at the start, would leave them damaged.
 *
 * After the time limit or a cancel, the command and all processes it started
 * are ended first, and only then does the promise resolve.
 */
function runInstallCommand(
    program: string,
    version: string,
    folder: string,
    options: Omit<InstallOptions, "saveNote">,
): Promise<InstallResult> {
    const { signal, timeoutMs = INSTALL_LIMIT_MS } = options;
    const env: NodeJS.ProcessEnv = {
        ...process.env,
        XDG_CONFIG_HOME: folder,
        // OpenCode would also read settings in the folders above the current one.
        // It always reads ~/.opencode, so plugins are switched off as a whole.
        OPENCODE_DISABLE_PROJECT_CONFIG: "1",
        OPENCODE_PURE: "1",
    };
    for (const name of SETTINGS_VARIABLES) delete env[name];
    return inRootAsyncContext(
        () =>
            new Promise<InstallResult>((finish) => {
                let exited = false;
                let stopped: { reason: string; done: Promise<void> } | undefined;
                let timer: ReturnType<typeof setTimeout> | undefined;
                const settle = (result: InstallResult) => {
                    clearTimeout(timer);
                    signal.removeEventListener("abort", cancel);
                    finish(result);
                };
                const stop = (reason: string) => {
                    if (stopped || exited) return;
                    stopped = { reason, done: endCommand(child) };
                };
                const cancel = () => stop("cancelled");

                let child: ChildProcess;
                try {
                    child = spawn(
                        program,
                        ["plugin", `${PACKAGE_NAME}@${version}`, "--global", "--force"],
                        {
                            cwd: folder,
                            env,
                            stdio: "ignore",
                            windowsHide: true,
                            // Its own process group, so that all of it can be ended.
                            detached: process.platform !== "win32",
                        },
                    );
                } catch (error) {
                    settle({ ok: false, reason: String(error) });
                    return;
                }
                child.on("error", (error) => {
                    // Without a process id the program was never started.
                    if (child.pid !== undefined) return;
                    exited = true;
                    settle({ ok: false, reason: String(error) });
                });
                child.on("exit", (code, endedBy) => {
                    exited = true;
                    if (stopped) {
                        const { reason, done } = stopped;
                        void done.then(() => settle({ ok: false, reason }));
                    } else if (code === 0) settle({ ok: true });
                    else settle({ ok: false, reason: `ended with ${endedBy ?? code}` });
                });
                timer = setTimeout(
                    () => stop(`did not end within ${timeoutMs / 1000} seconds`),
                    timeoutMs,
                );
                timer.unref?.();
                signal.addEventListener("abort", cancel, { once: true });
            }),
    );
}

/**
 * Let OpenCode install a version into its package folder. The person's settings
 * stay as they are, whatever happens.
 */
export async function installVersion(
    program: string,
    version: string,
    options: InstallOptions,
): Promise<InstallResult> {
    if (options.signal.aborted) return { ok: false, reason: "cancelled" };
    // Only the owner can look into a folder made this way.
    const folder = mkdtempSync(temporaryPath());
    const note = { version, folder, startedMs: Date.now() };
    try {
        options.saveNote(note);
    } catch (error) {
        rmSync(folder, { recursive: true, force: true });
        throw error;
    }
    const result = await runInstallCommand(program, version, folder, options);
    if (cleanUpInstall(note)) options.saveNote(undefined);
    if (result.ok && !isInstalled(version)) {
        return { ok: false, reason: "the package is not complete" };
    }
    return result;
}
