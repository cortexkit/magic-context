import { createHash } from "node:crypto";
import {
    closeSync,
    lstatSync,
    openSync,
    readdirSync,
    readSync,
    rmdirSync,
    unlinkSync,
} from "node:fs";
import * as path from "node:path";
import { drainBackgroundBatches } from "../../shared/background-batch-drain";
import { getMagicContextStorageDir } from "../../shared/data-path";
import type { Database } from "../../shared/sqlite";
import { withStorageFileMutex } from "../../shared/storage-file-mutex";

export const PI_SERVED_ARRAY_DIGESTS_DIR = "pi-served-array-digests";
export const PI_SERVED_ARRAY_BODIES_DIR = "pi-served-array-bodies";
export const PI_SERVED_TAG_NUMBERS_DIR = "pi-served-tag-numbers";

/** Match `pruneStaleLkgSlots` (7 days). */
export const PI_SERVED_ARRAY_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;
const DAY_MS = 24 * 60 * 60 * 1000;
const SWEEP_BATCH_SIZE = 32;
/** Cap files inspected per maintenance tick so large backlogs finish across ticks without stalling Pi. */
export const PI_SERVED_SWEEP_MAX_FILES_PER_TICK = 256;
const SESSION_ID_HEADER_BYTES = 4096;
const SESSION_STEM_FILE = /^([A-Za-z0-9._-]+)-([a-f0-9]{12})\.jsonl$/;
const ATOMIC_TEMP_FILE = /^[A-Za-z0-9._-]+-[a-f0-9]{12}\.jsonl\.[1-9]\d*\.[a-f0-9]{12}\.tmp$/;

export function piServedSessionFileStem(sessionId: string): string {
    const readable = sessionId.replace(/[^A-Za-z0-9._-]/g, "_").slice(0, 96);
    const hash = createHash("sha256").update(sessionId).digest("hex").slice(0, 12);
    return `${readable || "session"}-${hash}`;
}

export function piServedLedgerLockDir(filePath: string): string {
    return `${filePath}.locks`;
}

/**
 * Serialize appends, compaction, and sweep removal on a single session's
 * digest or body ledger, removing the empty lock directory afterward.
 */
export function withPiServedLedgerMutex<T>(filePath: string, work: () => T): T {
    const lockDir = piServedLedgerLockDir(filePath);
    try {
        return withStorageFileMutex(lockDir, work);
    } finally {
        try {
            rmdirSync(lockDir);
        } catch {
            // Another contender still owns a ticket or the directory is already gone.
        }
    }
}

export const piServedDigestLockDir = piServedLedgerLockDir;
export const withPiServedDigestMutex = withPiServedLedgerMutex;

export function getPiServedArrayDigestsFilePath(
    sessionId: string,
    storageDir = getMagicContextStorageDir(),
): string {
    return path.join(
        storageDir,
        PI_SERVED_ARRAY_DIGESTS_DIR,
        `${piServedSessionFileStem(sessionId)}.jsonl`,
    );
}

export function getPiServedArrayBodiesFilePath(
    sessionId: string,
    storageDir = getMagicContextStorageDir(),
): string {
    return path.join(
        storageDir,
        PI_SERVED_ARRAY_BODIES_DIR,
        `${piServedSessionFileStem(sessionId)}.jsonl`,
    );
}

export function getPiServedTagNumbersFilePath(
    sessionId: string,
    storageDir = getMagicContextStorageDir(),
): string {
    return path.join(
        storageDir,
        PI_SERVED_TAG_NUMBERS_DIR,
        `${piServedSessionFileStem(sessionId)}.jsonl`,
    );
}

function isRealStorageSubdirectory(storageDir: string, subDir: string): boolean {
    const dirPath = path.join(storageDir, subDir);
    const resolvedRoot = path.resolve(storageDir);
    const resolvedDir = path.resolve(dirPath);
    if (path.dirname(resolvedDir) !== resolvedRoot) return false;
    try {
        const stat = lstatSync(dirPath);
        return stat.isDirectory() && !stat.isSymbolicLink();
    } catch {
        return false;
    }
}

function removeRegularFile(filePath: string): boolean {
    try {
        const stat = lstatSync(filePath);
        if (!stat.isFile() || stat.isSymbolicLink()) return false;
        unlinkSync(filePath);
        return true;
    } catch {
        return false;
    }
}

interface StaleFileSnapshot {
    readonly mtimeMs: number;
    readonly size: number;
    readonly ino: number;
}

/**
 * Unlink a stale file only after verifying right before removal that its
 * `mtimeMs`, `size`, `ino`, and age have not changed since the earlier check.
 * Callers hold `withPiServedLedgerMutex(filePath, ...)` for digest/body ledgers
 * so appends and sweep removal never race on the same path.
 */
function removeUnchangedStaleFile(
    filePath: string,
    expected: StaleFileSnapshot,
    now: number,
): boolean {
    try {
        const current = lstatSync(filePath);
        if (!current.isFile() || current.isSymbolicLink()) return false;
        if (now - current.mtimeMs <= PI_SERVED_ARRAY_RETENTION_MS) return false;
        if (
            current.mtimeMs !== expected.mtimeMs ||
            current.size !== expected.size ||
            current.ino !== expected.ino
        ) {
            return false;
        }
        unlinkSync(filePath);
        return true;
    } catch {
        return false;
    }
}

const sessionRemovalHooks = new Set<
    (sessionId: string, storageDir: string, options: { removeTagNumbers: boolean }) => void
>();

/**
 * Let pi-plugin discard in-memory state and queued ledger writes for a session
 * that is being removed, without introducing a core -> pi-plugin import.
 */
export function registerPiServedSessionRemovalHook(
    hook: (sessionId: string, storageDir: string, options: { removeTagNumbers: boolean }) => void,
): () => void {
    sessionRemovalHooks.add(hook);
    return () => {
        sessionRemovalHooks.delete(hook);
    };
}

export interface RemovePiServedArrayFilesOptions {
    /**
     * Only remove `pi-served-tag-numbers` when the host session is permanently deleted
     * and cannot resume. Resets/reimports (`permanentlyDeleted = false`) keep the
     * tag-numbers ledger so a resumed session never reuses an already-served tag number.
     */
    readonly removeTagNumbers?: boolean;
    readonly storageDir?: string;
}

/**
 * Remove a session's served-array files in the Pi served-* directories.
 * Called alongside `removeTokenCountSidecar` on session deletion.
 */
export function removePiServedArrayFiles(
    sessionId: string,
    optionsOrStorageDir: RemovePiServedArrayFilesOptions | string = {},
): void {
    const options: RemovePiServedArrayFilesOptions =
        typeof optionsOrStorageDir === "string"
            ? { storageDir: optionsOrStorageDir, removeTagNumbers: true }
            : optionsOrStorageDir;
    const storageDir = options.storageDir ?? getMagicContextStorageDir();
    const removeTagNumbers = options.removeTagNumbers ?? true;
    for (const hook of sessionRemovalHooks) {
        try {
            hook(sessionId, storageDir, { removeTagNumbers });
        } catch {
            // Cleanup hooks must never abort session deletion.
        }
    }
    const fileName = `${piServedSessionFileStem(sessionId)}.jsonl`;
    const subDirs = removeTagNumbers
        ? ([
              PI_SERVED_ARRAY_DIGESTS_DIR,
              PI_SERVED_ARRAY_BODIES_DIR,
              PI_SERVED_TAG_NUMBERS_DIR,
          ] as const)
        : ([PI_SERVED_ARRAY_DIGESTS_DIR, PI_SERVED_ARRAY_BODIES_DIR] as const);
    for (const subDir of subDirs) {
        if (!isRealStorageSubdirectory(storageDir, subDir)) continue;
        removeRegularFile(path.join(storageDir, subDir, fileName));
    }
}

function loadActiveLkgSessionStems(db: Database): Set<string> | null {
    try {
        const rows = db.prepare("SELECT session_id FROM lkg_slots").all() as Array<{
            session_id: string;
        }>;
        const stems = new Set<string>();
        for (const row of rows) {
            if (typeof row.session_id === "string" && row.session_id.length > 0) {
                stems.add(`${piServedSessionFileStem(row.session_id)}.jsonl`);
            }
        }
        return stems;
    } catch {
        // If lkg_slots cannot be inspected (e.g. partial test DB or busy lock),
        // fail closed and skip sweeping rather than risking deletion of an active slot's ledger.
        return null;
    }
}

/**
 * Resolve the exact `session_id` for a ledger filename so we can run a single-row
 * `SELECT 1 FROM lkg_slots WHERE session_id = ?` lookup before deleting.
 * Fast path verifies the readable filename prefix against its SHA-256 suffix
 * without reading the file; slow path reads the leading header bytes for long
 * or sanitized session IDs.
 */
function resolveLedgerSessionId(entry: string, filePath: string): string | null {
    const match = SESSION_STEM_FILE.exec(entry);
    if (!match) return null;
    const readable = match[1];
    if (readable && `${piServedSessionFileStem(readable)}.jsonl` === entry) {
        return readable;
    }
    let fd: number | undefined;
    try {
        fd = openSync(filePath, "r");
        const buf = Buffer.allocUnsafe(SESSION_ID_HEADER_BYTES);
        const bytesRead = readSync(fd, buf, 0, buf.length, 0);
        if (bytesRead <= 0) return null;
        const head = buf.subarray(0, bytesRead).toString("utf8");
        const idMatch = /"session_id"\s*:\s*("(?:\\.|[^"\\])*")/.exec(head);
        if (!idMatch?.[1]) return null;
        const parsed = JSON.parse(idMatch[1]) as unknown;
        if (typeof parsed === "string" && `${piServedSessionFileStem(parsed)}.jsonl` === entry) {
            return parsed;
        }
        return null;
    } catch {
        return null;
    } finally {
        if (fd !== undefined) {
            try {
                closeSync(fd);
            } catch {
                // Ignore close error on read-only probe.
            }
        }
    }
}

interface SweepCursor {
    readonly dirIndex: 0 | 1;
    readonly afterEntry: string;
    readonly cachedEntries?: readonly string[];
    readonly cachedIndex?: number;
}

interface SweepState {
    lastCompletedAt?: number;
    cursor?: SweepCursor;
}

const sweepStateByDir = new Map<string, SweepState>();

export function resetPiServedArraySweepThrottleForTests(): void {
    sweepStateByDir.clear();
}

export interface SweepPiServedArrayOptions {
    readonly batchSize?: number;
    readonly maxFilesPerTick?: number;
    readonly budgetMs?: number;
    readonly yieldFn?: () => Promise<void>;
}

const SWEEP_DIRS = [
    { subDir: PI_SERVED_ARRAY_DIGESTS_DIR, kind: "digest" as const, dirIndex: 0 as const },
    { subDir: PI_SERVED_ARRAY_BODIES_DIR, kind: "body" as const, dirIndex: 1 as const },
] as const;

function readBusyTimeoutMs(db: Database): number {
    try {
        const row = db.prepare("PRAGMA busy_timeout").get() as Record<string, unknown> | undefined;
        const val = row ? Object.values(row)[0] : undefined;
        return typeof val === "number" && Number.isFinite(val) && val >= 0 ? val : 0;
    } catch {
        return 0;
    }
}

/**
 * Run `work` inside a short, nonwaiting `BEGIN IMMEDIATE` transaction so the
 * final `lkg_slots` check and `unlinkSync` cannot interleave with a peer
 * connection committing a new slot. If the SQLite write lock is held, skips
 * immediately (`undefined`) without blocking Pi.
 */
function runUnderNonWaitingImmediateTx<T>(db: Database, work: () => T): T | undefined {
    const previousTimeout = readBusyTimeoutMs(db);
    let begun = false;
    try {
        if (previousTimeout !== 0) db.exec("PRAGMA busy_timeout = 0");
        try {
            db.exec("BEGIN IMMEDIATE");
            begun = true;
        } catch {
            // Database write lock is busy or unavailable; skip this file safely.
            return undefined;
        }
        const result = work();
        db.exec("COMMIT");
        begun = false;
        return result;
    } finally {
        if (begun) {
            try {
                db.exec("ROLLBACK");
            } catch {
                // Ignore rollback error if transaction already ended.
            }
        }
        if (previousTimeout !== 0) {
            try {
                db.exec(`PRAGMA busy_timeout = ${previousTimeout}`);
            } catch {
                // Ignore restore error if connection was closed.
            }
        }
    }
}

/**
 * Sweep stale `pi-served-array-digests` and `pi-served-array-bodies` files older than
 * the LKG retention window (7 days) whose session has no `lkg_slots` row.
 * `pi-served-tag-numbers` is intentionally excluded: it is never removed by age while
 * its session exists, only on permanent session deletion.
 *
 * Loads active `lkg_slots` session stems once per sweep, caches each directory's sorted
 * listing across continuation ticks so large backlogs are not re-read and re-sorted on
 * every slice, caps candidate collection and inspection to `maxFilesPerTick`, yields
 * between bounded batches, and protects each ledger unlink by acquiring
 * `withPiServedLedgerMutex`, resolving the session ID outside the DB lock (leaving files
 * with unprovable session IDs untouched without extra table scans), and running the
 * final `SELECT 1 FROM lkg_slots WHERE session_id = ?` check plus unchanged-file unlink
 * atomically inside a nonwaiting `BEGIN IMMEDIATE` transaction.
 */
export async function sweepPiServedArrayFiles(
    db: Database,
    now = Date.now(),
    storageDir = getMagicContextStorageDir(),
    options: SweepPiServedArrayOptions = {},
): Promise<{ removedDigests: number; removedBodies: number }> {
    const state = sweepStateByDir.get(storageDir);
    if (
        state?.lastCompletedAt !== undefined &&
        !state.cursor &&
        now - state.lastCompletedAt < DAY_MS
    ) {
        return { removedDigests: 0, removedBodies: 0 };
    }
    const activeFiles = loadActiveLkgSessionStems(db);
    if (!activeFiles) return { removedDigests: 0, removedBodies: 0 };

    const checkSlotStmt = db.prepare("SELECT 1 FROM lkg_slots WHERE session_id = ?");

    interface SweepCandidate {
        readonly dirIndex: 0 | 1;
        readonly kind: "digest" | "body";
        readonly entry: string;
        readonly filePath: string;
        readonly isLedgerFile: boolean;
        readonly entries: readonly string[];
        readonly entryIndex: number;
    }

    const maxFilesPerTick = Math.max(
        1,
        options.maxFilesPerTick ?? PI_SERVED_SWEEP_MAX_FILES_PER_TICK,
    );
    const resumeCursor = state?.cursor;
    const candidates: SweepCandidate[] = [];
    let reachedCap = false;

    for (const { subDir, kind, dirIndex } of SWEEP_DIRS) {
        if (resumeCursor && dirIndex < resumeCursor.dirIndex) continue;
        if (!isRealStorageSubdirectory(storageDir, subDir)) continue;
        const dirPath = path.join(storageDir, subDir);
        const reusingCachedListing =
            resumeCursor !== undefined &&
            dirIndex === resumeCursor.dirIndex &&
            resumeCursor.cachedEntries !== undefined;
        let entries: readonly string[];
        if (reusingCachedListing) {
            entries = resumeCursor.cachedEntries;
        } else {
            try {
                entries = readdirSync(dirPath).sort();
            } catch {
                continue;
            }
        }
        const afterEntry =
            resumeCursor && dirIndex === resumeCursor.dirIndex ? resumeCursor.afterEntry : "";
        let startIndex = 0;
        if (reusingCachedListing && resumeCursor.cachedIndex !== undefined) {
            startIndex = Math.max(0, resumeCursor.cachedIndex);
        }
        for (let i = startIndex; i < entries.length; i++) {
            const entry = entries[i];
            if (!entry) continue;
            if (afterEntry && entry <= afterEntry) continue;
            const isLedgerFile = SESSION_STEM_FILE.test(entry);
            const isTempFile = !isLedgerFile && ATOMIC_TEMP_FILE.test(entry);
            if (!isLedgerFile && !isTempFile) continue;
            if (isLedgerFile && activeFiles.has(entry)) continue;
            candidates.push({
                dirIndex,
                kind,
                entry,
                filePath: path.join(dirPath, entry),
                isLedgerFile,
                entries,
                entryIndex: i,
            });
            if (candidates.length >= maxFilesPerTick) {
                reachedCap = true;
                break;
            }
        }
        if (reachedCap) break;
    }

    const limit = candidates.length;
    const batchSize = Math.max(1, options.batchSize ?? SWEEP_BATCH_SIZE);
    let cursor = 0;
    let removedDigests = 0;
    let removedBodies = 0;

    await drainBackgroundBatches(
        () => {
            if (cursor >= limit) return false;
            const end = Math.min(limit, cursor + batchSize);
            for (; cursor < end; cursor++) {
                const candidate = candidates[cursor];
                if (!candidate) continue;
                const { kind, entry, filePath, isLedgerFile } = candidate;
                try {
                    const initial = lstatSync(filePath);
                    if (!initial.isFile() || initial.isSymbolicLink()) continue;
                    if (now - initial.mtimeMs <= PI_SERVED_ARRAY_RETENTION_MS) continue;
                    const expected: StaleFileSnapshot = {
                        mtimeMs: initial.mtimeMs,
                        size: initial.size,
                        ino: initial.ino,
                    };
                    const deleted = isLedgerFile
                        ? withPiServedLedgerMutex(filePath, () => {
                              // Resolve session ID before taking the SQLite write lock.
                              // If neither filename nor header proves the session ID,
                              // leave the file untouched without extra table scans.
                              const sessionId = resolveLedgerSessionId(entry, filePath);
                              if (sessionId === null) return false;
                              return (
                                  runUnderNonWaitingImmediateTx(db, () => {
                                      if (checkSlotStmt.get(sessionId) != null) return false;
                                      return removeUnchangedStaleFile(filePath, expected, now);
                                  }) ?? false
                              );
                          })
                        : removeUnchangedStaleFile(filePath, expected, now);
                    if (deleted) {
                        if (kind === "digest") removedDigests++;
                        else removedBodies++;
                    }
                } catch {
                    // Another process may have replaced or removed the file, or mutex contended.
                }
            }
            return cursor < limit;
        },
        { budgetMs: options.budgetMs ?? 2000, yieldFn: options.yieldFn },
    );

    if (!reachedCap && cursor >= candidates.length) {
        sweepStateByDir.set(storageDir, { lastCompletedAt: now, cursor: undefined });
    } else if (cursor > 0) {
        const lastProcessed = candidates[cursor - 1];
        if (lastProcessed) {
            const hasMoreInDir = lastProcessed.entryIndex + 1 < lastProcessed.entries.length;
            const hasMoreDirs = lastProcessed.dirIndex + 1 < SWEEP_DIRS.length;
            if (!hasMoreInDir && !hasMoreDirs) {
                sweepStateByDir.set(storageDir, { lastCompletedAt: now, cursor: undefined });
            } else {
                sweepStateByDir.set(storageDir, {
                    lastCompletedAt: state?.lastCompletedAt,
                    cursor: {
                        dirIndex: hasMoreInDir
                            ? lastProcessed.dirIndex
                            : ((lastProcessed.dirIndex + 1) as 0 | 1),
                        afterEntry: hasMoreInDir ? lastProcessed.entry : "",
                        cachedEntries: hasMoreInDir ? lastProcessed.entries : undefined,
                        cachedIndex: hasMoreInDir ? lastProcessed.entryIndex + 1 : undefined,
                    },
                });
            }
        }
    }

    return { removedDigests, removedBodies };
}
