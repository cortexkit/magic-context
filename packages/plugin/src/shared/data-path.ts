import {
    accessSync,
    constants,
    existsSync,
    lstatSync,
    mkdirSync,
    readFileSync,
    readlinkSync,
    realpathSync,
    unlinkSync,
    writeFileSync,
} from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { getHarness, type HarnessId } from "./harness";
import { log } from "./logger";
import { createTestTempDir } from "./test-temp-dir";

export function getDataDir(): string {
    // The hosts treat an empty value as not set. As a path it would be the working folder.
    return process.env.XDG_DATA_HOME || path.join(os.homedir(), ".local", "share");
}

const TEMP_DIR_UNUSABLE_CODES = ["EACCES", "EPERM", "EROFS", "ENOTDIR", "ELOOP", "EEXIST"];
const usableTempDirs = new Map<string, boolean>();

/**
 * Whether `<tmp>/<harness>/magic-context` can hold this account's log and
 * historian dumps. Creates it if it is missing.
 *
 * On Linux all accounts share one temp folder, so the folder may belong to
 * whoever started the harness first. Then it is no place for private text, even
 * when it is open to everyone. The owner is read without following links: a link
 * of our own is a choice of this account, another account's link is not.
 *
 * A full disk or a read error says nothing about the folder and would hit any
 * other place as well, so it doesn't move the log.
 *
 * `uid` is for tests; null means a system without user ids, such as Windows.
 */
export function canUseTempDir(
    harness: HarnessId,
    uid: number | null = process.getuid?.() ?? null,
): boolean {
    try {
        for (const dir of [
            path.join(os.tmpdir(), harness),
            path.join(os.tmpdir(), harness, "magic-context"),
        ]) {
            mkdirSync(dir, { recursive: true, mode: 0o700 });
            if (uid !== null && lstatSync(dir).uid !== uid) return false;
            accessSync(dir, constants.W_OK);
        }
        return true;
    } catch (error) {
        const code = (error as NodeJS.ErrnoException | null)?.code ?? "";
        return !TEMP_DIR_UNUSABLE_CODES.includes(code);
    }
}

/**
 * Per-harness scratch directory under the OS temp dir.
 *
 * Layout:
 *   - OpenCode: `${os.tmpdir()}/opencode/magic-context/`
 *   - Pi:       `${os.tmpdir()}/pi/magic-context/`
 *   - OMP:      `${os.tmpdir()}/omp/magic-context/`
 *
 * Why a per-harness subtree of `os.tmpdir()`:
 *   1. OpenCode Desktop runs as an Electron app with a permission sandbox.
 *      Writing to arbitrary tmp paths can trigger user-visible permission
 *      prompts; the `${tmpdir}/opencode/` subtree is allow-listed by
 *      OpenCode, so anything we put under it never asks for permission.
 *   2. Splitting harnesses keeps their logs and historian dump directories
 *      cleanly separated. `doctor --issue` for each harness reports diagnostics
 *      from the matching subtree, so issue reports do not include another
 *      harness's log noise.
 *   3. Pi has no permission sandbox, so the path choice is purely
 *      cosmetic for Pi — it just keeps the layout symmetric.
 *
 * An account that cannot use this folder gets `logs/<harness>` in its own data
 * folder instead. That is decided once per process, so a log never changes its
 * place while the host runs.
 *
 * Pass an explicit `harness` only when the caller already knows the
 * harness without relying on the global `setHarness()` state (e.g. the
 * CLI's doctor commands, which target a specific harness regardless of
 * which plugin is loaded). Production runtime callers should omit it so
 * the helper picks up the boot-time harness automatically.
 */
export function getMagicContextTempDir(harness: HarnessId = getHarness()): string {
    const defaultDir = path.join(os.tmpdir(), harness, "magic-context");
    let usable = usableTempDirs.get(defaultDir);
    if (usable === undefined) {
        usable = canUseTempDir(harness);
        usableTempDirs.set(defaultDir, usable);
    }
    if (usable) return defaultDir;
    const fallbackDir = path.join(getMagicContextStorageDir(), "logs", harness);
    try {
        mkdirSync(fallbackDir, { recursive: true, mode: 0o700 });
    } catch {
        // The logger creates its folder again and counts a failure as a lost write.
    }
    return fallbackDir;
}

/**
 * Standard log file path the plugin writes to. Each harness writes to a
 * separate log under its own subtree so a machine running multiple harnesses
 * does not interleave session traces.
 *
 * The plugin's buffered logger calls this on every flush rather than
 * caching, so the boot-time `setHarness()` call is reflected in the next
 * flush.
 */
export function getMagicContextLogPath(harness: HarnessId = getHarness()): string {
    // An explicit override wins over the harness temp-dir default, so users on
    // sandboxed/ephemeral setups (Docker, CI) can point the diagnostic log at a
    // persistent or shared path. Blank/whitespace is treated as unset.
    const envPath = process.env.MAGIC_CONTEXT_LOG_PATH?.trim();
    if (envPath) return envPath;
    return path.join(getMagicContextTempDir(harness), "magic-context.log");
}

/**
 * Root directory for historian response dumps: debug copies of one historian
 * pass's raw output, kept only when the pass fails validation. Each session
 * writes into its own subdirectory (see getMagicContextHistorianSessionDir).
 *
 * The dumps belong to the session, not to a project, and the model never
 * reads them, so they live in the per-harness temp subtree next to the log.
 * Per-harness so `doctor --issue` for each harness reports only its own
 * historian artifacts. Plugin versions before 0.18 wrote dumps directly into
 * this directory without a session subdirectory; doctor lists those as legacy.
 */
export function getMagicContextHistorianDir(harness: HarnessId = getHarness()): string {
    return path.join(getMagicContextTempDir(harness), "historian");
}

/**
 * Per-session historian dump directory:
 * `${os.tmpdir()}/<harness>/magic-context/historian/<session-id>/`.
 *
 * The session id is reduced to filename-safe characters, and an id that would
 * resolve to the historian root or its parent (empty, `.` or `..`) is replaced
 * with a fixed name, so a dump can never land outside its session directory.
 */
export function getMagicContextHistorianSessionDir(
    sessionId: string,
    harness: HarnessId = getHarness(),
): string {
    const safeSessionId = sessionId.replace(/[^a-zA-Z0-9._-]/g, "-");
    const directoryName = /^\.*$/.test(safeSessionId) ? "unknown-session" : safeSessionId;
    return path.join(getMagicContextHistorianDir(harness), directoryName);
}

/**
 * Project-local magic-context artifact directory.
 *
 * Layout: `<project-directory>/.cortexkit/magic-context/`
 *
 * Used for the dreamer's docs-update proposals, which target the project's own
 * ARCHITECTURE.md and STRUCTURE.md and so are project files by design.
 *
 * `.cortexkit/` is the shared CortexKit per-project dir (also holds the
 * project config `magic-context.jsonc`). Because the generated artifacts
 * shouldn't dirty the user's repo, each writer ensures a self-ignoring
 * `.gitignore` inside this subdir (see ensureCortexKitArtifactGitignore) while
 * leaving `*.jsonc` config tracked.
 *
 * Historian response dumps used to be written to `historian/` under this
 * directory. They now go to the per-harness temp subtree (see
 * getMagicContextHistorianSessionDir) because they belong to a session, not a
 * project, and the model never reads them. Old dumps already in projects are
 * left in place; `doctor` still lists them.
 *
 * Logger does NOT use this — log files stay in the per-harness tmp subtree
 * because they are written by the plugin process itself and span
 * sessions/projects.
 */
export function getProjectMagicContextDir(directory: string): string {
    return path.join(directory, ".cortexkit", "magic-context");
}

/**
 * Hide artifacts and their ignore file without hiding the sibling project
 * config. Retire our old shared-file block only after the nested rule is ready,
 * preserving all bytes outside our complete fences.
 *
 * Best-effort: a write failure never blocks an artifact write (the caller
 * already degrades gracefully on its own write failures).
 */
export function ensureCortexKitArtifactGitignore(directory: string): void {
    try {
        const artifactDir = getProjectMagicContextDir(directory);
        const gitignorePath = path.join(artifactDir, ".gitignore");
        mkdirSync(artifactDir, { recursive: true });
        if (!existsSync(gitignorePath) || readFileSync(gitignorePath, "utf8") !== "*\n") {
            writeFileSync(gitignorePath, "*\n", "utf8");
        }

        const sharedPath = path.join(directory, ".cortexkit", ".gitignore");
        if (!existsSync(sharedPath)) return;
        // A byte-preserving encoding keeps even non-UTF8 sibling entries intact.
        const existing = readFileSync(sharedPath).toString("latin1");
        // Do not cross another module's fence if an old block is incomplete.
        const next = existing.replace(
            /^# >>> cortexkit:magic-context\r?\n(?:(?!^# (?:>>>|<<<) cortexkit:)[\s\S])*?^# <<< cortexkit:magic-context(?:\r?\n|$)/gm,
            "",
        );
        if (next === existing) return;
        const remaining = Buffer.from(next, "latin1");
        if (remaining.toString("utf8").trim() === "") unlinkSync(sharedPath);
        else writeFileSync(sharedPath, remaining);
    } catch (error) {
        log("Failed to ensure project artifact gitignore", { directory, error: String(error) });
    }
}

export function getOpenCodeStorageDir(): string {
    return path.join(getDataDir(), "opencode", "storage");
}

/**
 * Resolve the shared magic-context storage directory.
 *
 * Magic-context's own data (compartments, facts, memories, embeddings, dream
 * runs, notes, etc.) lives at this path regardless of which harness loaded the
 * plugin (OpenCode or Pi). This enables:
 *   - Shared project memories across harnesses
 *   - Shared embedding cache
 *   - Shared Dreamer runs (one per project per machine)
 *   - Future cross-harness session migration
 *
 * Resolution precedence: test isolation, MAGIC_CONTEXT_STORAGE_DIR, XDG data
 * home, then the platform default. The explicit override is a complete storage
 * directory and must be absolute so every process on a host selects one store.
 *
 * TEST-ISOLATION GUARD. `openDatabase()` has been guarded in
 * `resolveDatabasePath()` since the 2026-06-01 (v26) and 2026-06-19 (v41)
 * incidents, in which unisolated tests migrated the user's REAL shared DB.
 * Every OTHER caller bypassed that guard — notably the CLI doctors, which
 * build `join(getMagicContextStorageDir(), "context.db")` themselves and run
 * `PRAGMA integrity_check` against it. A test that deletes XDG_DATA_HOME to
 * exercise path fallbacks cannot restore isolation by setting
 * `process.env.HOME`: bun caches `os.homedir()` at startup, so `getDataDir()`
 * still resolves to the real home. MAGIC_CONTEXT_TEST_DATA_DIR — set by
 * `packages/plugin/test-preload.ts`, and restored by any test that touches it
 * — is honored here, so the preload's "cannot be defeated" guarantee holds for
 * every caller, not just `openDatabase()`. It is never set in production.
 *
 * CWD-INDEPENDENT BACKSTOP. The preload only runs when `bun test`'s CWD has a
 * bunfig wiring `[test] preload`. A run from a dir WITHOUT that wiring (a
 * package missing its bunfig, or a brand-new one) executes every *.test.ts with
 * NO preload, and this resolver would hand back the REAL shared path — which is
 * how the live DB reached v41. Bun sets NODE_ENV=test for EVERY `bun test`
 * regardless of CWD, and production never sets it, so that window redirects to
 * a memoized throwaway dir instead. It lives here rather than in
 * `resolveDatabasePath()` so direct callers (the CLI doctors' own
 * `PRAGMA integrity_check`, announcements, the models.dev cache) are covered
 * too — they never go through the DB resolver.
 *
 * In production, MAGIC_CONTEXT_STORAGE_DIR takes precedence over XDG_DATA_HOME.
 * Test isolation remains authoritative so an ambient override cannot redirect
 * a test into a user's real shared database.
 */
export type MagicContextStorageSource =
    | "test isolation"
    | "environment override"
    | "XDG_DATA_HOME"
    | "platform default";

export interface MagicContextStorageResolution {
    path: string;
    source: MagicContextStorageSource;
}

export function getMagicContextStorageResolution(): MagicContextStorageResolution {
    const testDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR?.trim();
    if (testDataDir) {
        const perTestDataHome = process.env.XDG_DATA_HOME?.trim();
        if (perTestDataHome && path.resolve(perTestDataHome) !== path.resolve(testDataDir)) {
            return {
                path: path.join(perTestDataHome, "cortexkit", "magic-context"),
                source: "test isolation",
            };
        }
        return {
            path: path.join(testDataDir, "cortexkit", "magic-context"),
            source: "test isolation",
        };
    }
    if (process.env.NODE_ENV === "test") {
        return { path: getTestBackstopStorageDir(), source: "test isolation" };
    }
    const explicitStorageDir = process.env.MAGIC_CONTEXT_STORAGE_DIR?.trim();
    if (explicitStorageDir) {
        if (!path.isAbsolute(explicitStorageDir)) {
            throw new Error("MAGIC_CONTEXT_STORAGE_DIR must be an absolute path");
        }
        return { path: explicitStorageDir, source: "environment override" };
    }
    const xdgDataHome = process.env.XDG_DATA_HOME?.trim();
    if (xdgDataHome) {
        return {
            path: path.join(xdgDataHome, "cortexkit", "magic-context"),
            source: "XDG_DATA_HOME",
        };
    }
    return {
        path: path.join(os.homedir(), ".local", "share", "cortexkit", "magic-context"),
        source: "platform default",
    };
}

export function getMagicContextStorageDir(): string {
    return getMagicContextStorageResolution().path;
}

function canonicalizeStoragePath(value: string, seen = new Set<string>()): string {
    const absolute = path.resolve(value);
    if (seen.has(absolute)) return absolute;
    seen.add(absolute);

    try {
        return realpathSync.native(absolute);
    } catch {
        try {
            if (lstatSync(absolute).isSymbolicLink()) {
                const target = readlinkSync(absolute);
                const resolvedTarget = path.isAbsolute(target)
                    ? target
                    : path.resolve(path.dirname(absolute), target);
                return canonicalizeStoragePath(resolvedTarget, seen);
            }
        } catch {
            // The path may not exist yet; resolve the nearest existing parent below.
        }

        const parent = path.dirname(absolute);
        if (parent === absolute) return absolute;
        const resolvedParent = canonicalizeStoragePath(parent, seen);
        return path.resolve(resolvedParent, path.basename(absolute));
    }
}

/** Whether the resolved store is outside the default CortexKit backup directory. */
export function isMagicContextStorageOutsideEngram(
    storageDir = getMagicContextStorageDir(),
    backupDir = path.join(os.homedir(), ".local", "share", "cortexkit", "magic-context"),
): boolean {
    const resolvedStorageDir = canonicalizeStoragePath(storageDir);
    const resolvedBackupDir = canonicalizeStoragePath(backupDir);
    const relative = path.relative(resolvedBackupDir, resolvedStorageDir);
    return path.isAbsolute(relative) || relative === ".." || relative.startsWith(`..${path.sep}`);
}

const STORAGE_BACKUP_WARNING_CHECKED = Symbol.for("magic-context.storage-backup-warning-checked");

/** Claim the process-wide startup check so multiple host entries log at most once. */
export function claimStorageBackupWarningCheck(): boolean {
    const processState = globalThis as unknown as { [key: symbol]: boolean | undefined };
    if (processState[STORAGE_BACKUP_WARNING_CHECKED]) return false;
    processState[STORAGE_BACKUP_WARNING_CHECKED] = true;
    return true;
}

let testBackstopStorageDir: string | null = null;
let testBackstopWarned = false;

/**
 * Memoized per process so repeated calls in the same unisolated test resolve to
 * the SAME path — `openDatabase()` caches by path, and a fresh temp dir per call
 * would defeat that cache and hand back different DB handles.
 */
function getTestBackstopStorageDir(): string {
    if (!testBackstopStorageDir) {
        // Registered so the test preload's exit cleanup removes it; the preload's
        // stale sweep also recognizes the prefix.
        const { dir } = createTestTempDir("mc-test-db-backstop-");
        testBackstopStorageDir = path.join(dir, "cortexkit", "magic-context");
    }
    if (!testBackstopWarned) {
        testBackstopWarned = true;
        // Deliberately console, not the logger: logger.ts imports this module.
        console.warn(
            "[magic-context] TEST BACKSTOP: NODE_ENV=test with no MAGIC_CONTEXT_TEST_DATA_DIR " +
                `— redirecting storage to a throwaway temp dir (${testBackstopStorageDir}) so no ` +
                "test can touch the user's real shared database. Wire `[test] preload` in this " +
                "package's bunfig.toml.",
        );
    }
    return testBackstopStorageDir;
}

/**
 * Legacy magic-context storage directory used by the OpenCode plugin before the
 * shared cortexkit path. Used only for one-time migration of existing data into
 * the new shared location. The legacy directory is left in place after copy so
 * users can roll back if needed; manual cleanup is safe after one stable
 * release.
 */
export function getLegacyOpenCodeMagicContextStorageDir(): string {
    return path.join(getOpenCodeStorageDir(), "plugin", "magic-context");
}

/**
 * Resolve OpenCode's cache base directory.
 *
 * OpenCode uses the `xdg-basedir` package, which — on every platform, including
 * Windows — falls back to `<homedir>/.cache` when `XDG_CACHE_HOME` is unset.
 * A previous Windows-specific branch that resolved to `%LOCALAPPDATA%` did not
 * match OpenCode's own resolution and caused `doctor --force` to target a
 * non-existent directory, leaving the real cache at `C:\Users\<user>\.cache`
 * untouched.
 */
export function getCacheDir(): string {
    return process.env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache");
}

export function getOpenCodeCacheDir(): string {
    return path.join(getCacheDir(), "opencode");
}
