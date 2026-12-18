import { createHash } from "node:crypto";
import { lstatSync, readdirSync, rmdirSync, unlinkSync } from "node:fs";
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
const SESSION_STEM_FILE = /^[A-Za-z0-9._-]+-[a-f0-9]{12}\.jsonl$/;
const ATOMIC_TEMP_FILE = /^[A-Za-z0-9._-]+-[a-f0-9]{12}\.jsonl\.[1-9]\d*\.[a-f0-9]{12}\.tmp$/;

export function piServedSessionFileStem(sessionId: string): string {
    const readable = sessionId.replace(/[^A-Za-z0-9._-]/g, "_").slice(0, 96);
    const hash = createHash("sha256").update(sessionId).digest("hex").slice(0, 12);
    return `${readable || "session"}-${hash}`;
}

export function piServedDigestLockDir(filePath: string): string {
    return `${filePath}.locks`;
}

/**
 * Serialize read-modify-write (compaction) against concurrent appends/reads on a
 * single session's digest ledger, removing the empty lock directory afterward.
 */
export function withPiServedDigestMutex<T>(filePath: string, work: () => T): T {
    const lockDir = piServedDigestLockDir(filePath);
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

interface ActiveLkgWatermark {
    readonly rowCount: number;
    readonly maxCapturedAt: number;
}

function readActiveLkgWatermark(db: Database): ActiveLkgWatermark | null {
    try {
        const row = db
            .prepare(
                "SELECT COUNT(*) AS row_count, COALESCE(MAX(captured_at), 0) AS max_captured_at FROM lkg_slots",
            )
            .get() as { row_count?: number; max_captured_at?: number } | undefined;
        if (!row) return null;
        return {
            rowCount: Number(row.row_count ?? 0),
            maxCapturedAt: Number(row.max_captured_at ?? 0),
        };
    } catch {
        return null;
    }
}

let lastSweep: { directory: string; at: number } | undefined;

export function resetPiServedArraySweepThrottleForTests(): void {
    lastSweep = undefined;
}

export interface SweepPiServedArrayOptions {
    readonly batchSize?: number;
    readonly budgetMs?: number;
    readonly yieldFn?: () => Promise<void>;
}

/**
 * Sweep stale `pi-served-array-digests` and `pi-served-array-bodies` files older than
 * the LKG retention window (7 days) whose session has no `lkg_slots` row.
 * `pi-served-tag-numbers` is intentionally excluded: it is never removed by age while
 * its session exists, only on permanent session deletion.
 *
 * Runs in bounded batches that yield between batches so large backlogs never stall Pi,
 * and reloads `lkg_slots` only when its aggregate watermark changes between batches or
 * before deleting a candidate file.
 */
export async function sweepPiServedArrayFiles(
    db: Database,
    now = Date.now(),
    storageDir = getMagicContextStorageDir(),
    options: SweepPiServedArrayOptions = {},
): Promise<{ removedDigests: number; removedBodies: number }> {
    if (lastSweep?.directory === storageDir && now - lastSweep.at < DAY_MS) {
        return { removedDigests: 0, removedBodies: 0 };
    }
    let watermark = readActiveLkgWatermark(db);
    let activeFiles = watermark ? loadActiveLkgSessionStems(db) : null;
    if (!watermark || !activeFiles) return { removedDigests: 0, removedBodies: 0 };

    const refreshActiveFilesIfChanged = (): Set<string> | null => {
        const current = readActiveLkgWatermark(db);
        if (!current) return null;
        if (
            watermark &&
            current.rowCount === watermark.rowCount &&
            current.maxCapturedAt === watermark.maxCapturedAt &&
            activeFiles
        ) {
            return activeFiles;
        }
        const reloaded = loadActiveLkgSessionStems(db);
        if (!reloaded) return null;
        watermark = current;
        activeFiles = reloaded;
        return reloaded;
    };

    interface SweepCandidate {
        readonly kind: "digest" | "body";
        readonly entry: string;
        readonly filePath: string;
        readonly isLedgerFile: boolean;
    }

    const candidates: SweepCandidate[] = [];
    const collectDir = (subDir: string, kind: "digest" | "body"): void => {
        if (!isRealStorageSubdirectory(storageDir, subDir)) return;
        const dirPath = path.join(storageDir, subDir);
        let entries: string[];
        try {
            entries = readdirSync(dirPath);
        } catch {
            return;
        }
        for (const entry of entries) {
            const isLedgerFile = SESSION_STEM_FILE.test(entry);
            const isTempFile = !isLedgerFile && ATOMIC_TEMP_FILE.test(entry);
            if (!isLedgerFile && !isTempFile) continue;
            if (isLedgerFile && activeFiles?.has(entry)) continue;
            candidates.push({
                kind,
                entry,
                filePath: path.join(dirPath, entry),
                isLedgerFile,
            });
        }
    };

    collectDir(PI_SERVED_ARRAY_DIGESTS_DIR, "digest");
    collectDir(PI_SERVED_ARRAY_BODIES_DIR, "body");

    const batchSize = Math.max(1, options.batchSize ?? SWEEP_BATCH_SIZE);
    let cursor = 0;
    let removedDigests = 0;
    let removedBodies = 0;

    await drainBackgroundBatches(
        () => {
            if (cursor >= candidates.length) return false;
            const end = Math.min(candidates.length, cursor + batchSize);
            for (; cursor < end; cursor++) {
                const candidate = candidates[cursor];
                if (!candidate) continue;
                const { kind, entry, filePath, isLedgerFile } = candidate;
                const removeIfStillStale = (): boolean => {
                    const stat = lstatSync(filePath);
                    if (!stat.isFile() || stat.isSymbolicLink()) return false;
                    if (now - stat.mtimeMs <= PI_SERVED_ARRAY_RETENTION_MS) return false;
                    if (isLedgerFile) {
                        const currentActive = refreshActiveFilesIfChanged();
                        if (!currentActive || currentActive.has(entry)) return false;
                    }
                    return removeRegularFile(filePath);
                };
                try {
                    const stat = lstatSync(filePath);
                    if (!stat.isFile() || stat.isSymbolicLink()) continue;
                    if (now - stat.mtimeMs <= PI_SERVED_ARRAY_RETENTION_MS) continue;
                    const deleted =
                        kind === "digest" && isLedgerFile
                            ? withPiServedDigestMutex(filePath, removeIfStillStale)
                            : removeIfStillStale();
                    if (deleted) {
                        if (kind === "digest") removedDigests++;
                        else removedBodies++;
                    }
                } catch {
                    // Another process may have replaced or removed the file, or mutex contended.
                }
            }
            return cursor < candidates.length;
        },
        { budgetMs: options.budgetMs ?? 2000, yieldFn: options.yieldFn },
    );

    if (cursor >= candidates.length) {
        lastSweep = { directory: storageDir, at: now };
    }

    return { removedDigests, removedBodies };
}
