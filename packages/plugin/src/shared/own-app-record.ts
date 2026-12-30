import {
    closeSync,
    constants,
    fstatSync,
    lstatSync,
    openSync,
    readSync,
    realpathSync,
    statSync,
} from "node:fs";
import { homedir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";

export type OwnApp = "opencode2" | "pi";
export type OwnAppState = "none" | "moving" | "new_plugin";

export const ownAppNotice = {
    moving: "Setup is moving your data to the new CortexKit plugin. Close this window and open it again when Setup is done.",
    new_plugin:
        "The new CortexKit plugin does this now. You can remove this one from your settings.",
} as const;

const MAX_FILE_BYTES = 16 * 1024;
const MAX_MOVE_MS = 10 * 60 * 1000;

interface RecordScope {
    app: OwnApp;
    configDir: string;
    env?: NodeJS.ProcessEnv;
    platform?: NodeJS.Platform;
}

function recordPath(app: OwnApp, env: NodeJS.ProcessEnv, platform: NodeJS.Platform): string {
    const dataHome =
        env.XDG_DATA_HOME ||
        (platform === "win32"
            ? env.LOCALAPPDATA || join(env.USERPROFILE || homedir(), "AppData", "Local")
            : join(env.HOME || homedir(), ".local", "share"));
    return join(dataHome, "cortexkit", "setup", "own-apps", `${app}.json`);
}

function readRecord(path: string): unknown {
    const before = lstatSync(path);
    if (!before.isFile() || before.size > MAX_FILE_BYTES) return null;
    // Setup replaces the file atomically. Check the opened handle as well as
    // the pathname so a replacement cannot make us read a link or a pipe.
    const fd = openSync(
        path,
        constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0),
    );
    try {
        const opened = fstatSync(fd);
        if (!opened.isFile() || opened.size > MAX_FILE_BYTES) return null;
        if (!constants.O_NOFOLLOW) {
            const current = lstatSync(path);
            if (!current.isFile() || opened.dev !== current.dev || opened.ino !== current.ino)
                return null;
        }
        const bytes = Buffer.alloc(MAX_FILE_BYTES + 1);
        let length = 0;
        while (length < bytes.length) {
            const count = readSync(fd, bytes, length, bytes.length - length, null);
            if (count === 0) break;
            length += count;
        }
        if (length > MAX_FILE_BYTES) return null;
        return JSON.parse(
            new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(0, length)),
        );
    } finally {
        closeSync(fd);
    }
}

function isTimestamp(value: unknown): value is number {
    return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function namesConfigDir(dirs: string[], configDir: string, platform: NodeJS.Platform): boolean {
    if (!configDir) return false;
    const actual = realpathSync.native(configDir);
    const stat = statSync(actual, { bigint: true });
    if (!stat.isDirectory()) return false;
    return dirs.some((dir) => {
        try {
            const candidate = realpathSync.native(dir);
            if (actual === candidate) return true;
            if (platform !== "darwin" && platform !== "win32") return false;
            // Ask the filesystem whether both spellings reach the same directory.
            // Lowercasing would conflate distinct folders on case-sensitive volumes.
            const other = statSync(candidate, { bigint: true });
            return stat.ino !== 0n && stat.ino === other.ino && stat.dev === other.dev;
        } catch {
            // Setup may also have listed folders that were later removed.
            return false;
        }
    });
}

/** Read Setup's decision without writing or starting any part of the plugin. */
export function ownAppRecord({
    app,
    configDir,
    now = Date.now(),
    env = process.env,
    platform = process.platform,
}: RecordScope & { now?: number }): OwnAppState {
    try {
        if (app !== "opencode2" && app !== "pi") return "none";
        const value = readRecord(recordPath(app, env, platform));
        if (!value || typeof value !== "object" || Array.isArray(value)) return "none";
        const {
            schema,
            app: owner,
            state,
            parts,
            config_dirs,
            until_ms,
        } = value as Record<string, unknown>;
        if (schema !== "ck.own-app/v1" || owner !== app) return "none";
        // Only what decides is checked. Setup may add parts and members later, and a
        // reader that refused those would start this plugin beside the new one.
        if (!Array.isArray(parts) || !parts.includes("magic-context")) return "none";
        if (!Array.isArray(config_dirs)) return "none";
        const dirs = config_dirs.filter(
            (dir): dir is string => typeof dir === "string" && isAbsolute(dir),
        );
        if (state === "moving") {
            if (
                !Number.isFinite(now) ||
                !isTimestamp(until_ms) ||
                until_ms <= now ||
                until_ms - now > MAX_MOVE_MS
            )
                return "none";
        } else if (state !== "new_plugin") {
            return "none";
        }
        return namesConfigDir(dirs, configDir, platform) ? state : "none";
    } catch {
        return "none";
    }
}

interface StartupDecision {
    state: OwnAppState;
    logged?: boolean;
    shown?: boolean;
}

const decisionsKey = Symbol.for("magic-context.own-app-startup");
const processGlobals = globalThis as typeof globalThis & {
    [decisionsKey]?: Map<string, StartupDecision>;
};

/** Setup can change its record while the host is open; only a new start adopts it. */
export function ownAppStartup(app: OwnApp, configDir: string): StartupDecision {
    // OpenCode 2 sets up per location and Pi can reload the same extension in
    // the same process. Server and UI entries can also come from separate bundles.
    const decisions = (processGlobals[decisionsKey] ??= new Map());
    const key = JSON.stringify([
        resolve(recordPath(app, process.env, process.platform)),
        resolve(configDir),
    ]);
    let decision = decisions.get(key);
    if (!decision) {
        decision = { state: ownAppRecord({ app, configDir }) };
        decisions.set(key, decision);
    }
    return decision;
}

const stepsAsideKey = Symbol.for("cortexkit.steps-aside/v1");
const stepsAsideStartsKey = Symbol.for("magic-context.steps-aside-starts");

/**
 * Tell CortexKit's new plugin in this process that the old one does nothing.
 * Beside an old plugin the new one leaves every chat alone, because two would
 * rewrite the same history. A project that still names the old plugin would
 * therefore get neither of them. All CortexKit plugins use this key and form.
 *
 * OpenCode 2 runs all folders in one process, and another folder may load a
 * version that doesn't step aside, so its note names the folder as the host
 * spells it. It can start one folder twice, with and without a workspace, so
 * the note goes only with the last start. Returns a function that ends this one.
 */
export function noteStepsAside(packageName: string, directory?: string): () => void {
    const notes = globalThis as typeof globalThis & {
        [stepsAsideKey]?: Set<string>;
        [stepsAsideStartsKey]?: Map<string, number>;
    };
    const entries = (notes[stepsAsideKey] ??= new Set());
    const starts = (notes[stepsAsideStartsKey] ??= new Map());
    const entry = directory === undefined ? packageName : `${packageName}\n${directory}`;
    entries.add(entry);
    starts.set(entry, (starts.get(entry) ?? 0) + 1);
    return () => {
        const left = (starts.get(entry) ?? 1) - 1;
        starts.set(entry, left);
        if (left === 0) entries.delete(entry);
    };
}
