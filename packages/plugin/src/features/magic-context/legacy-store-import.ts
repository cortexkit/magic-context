import { randomBytes } from "node:crypto";
import {
    closeSync,
    existsSync,
    fsyncSync,
    linkSync,
    lstatSync,
    openSync,
    readdirSync,
    renameSync,
    rmSync,
} from "node:fs";
import { basename, dirname, join } from "node:path";
import { getErrorMessage } from "../../shared/error-message";
import { log } from "../../shared/logger";
import { isPidAlive, readProcessStartTime } from "../../shared/rpc-utils";
import { Database, isTransientSqliteError, openImmutableDatabase } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import {
    copyStorageTreeSync,
    LEGACY_IMPORT_TEMP_NAME,
    syncStorageDirectorySync,
    writeStorageFileSync,
} from "../../shared/storage-permissions";

/** The two steps a test replaces to reach a damaged copy, a race or a file system without hard links. */
export interface LegacyStoreImportSteps {
    writeSnapshot(source: Database, snapshotPath: string): void;
    link(existingPath: string, newPath: string): void;
}

const defaultSteps: LegacyStoreImportSteps = {
    writeSnapshot: (source, snapshotPath) => {
        source.prepare("VACUUM INTO ?").run(snapshotPath);
    },
    link: linkSync,
};

/** Clock differences allowed between a file's time and a process start time. */
const OWNER_START_TOLERANCE_MS = 120_000;

/**
 * Whether a name in a folder is in use. A link whose target is missing counts:
 * it is somebody's choice of location, and a rename would replace it.
 */
export function isPathTaken(path: string): boolean {
    return lstatSync(path, { throwIfNoEntry: false }) !== undefined;
}

/**
 * Whether the process that wrote a temporary copy is gone. Its PID can belong to
 * another process by now, often in a container, where every run starts with the
 * same numbers. A process that started after the last write can't be the writer.
 */
function isTempOwnerGone(pid: number, lastWriteMs: number): boolean {
    if (isPidAlive(pid) === "dead") return true;
    const startedAt = readProcessStartTime(pid);
    return startedAt !== null && startedAt > lastWriteMs + OWNER_START_TOLERANCE_MS;
}

/** Remove the temporary copies that interrupted runs left in the storage folder. */
export function removeAbandonedLegacyImports(targetDbDir: string): void {
    let entries: string[];
    try {
        entries = readdirSync(targetDbDir);
    } catch (error) {
        if ((error as NodeJS.ErrnoException).code === "ENOENT") return;
        throw error;
    }
    for (const name of entries) {
        const pid = LEGACY_IMPORT_TEMP_NAME.exec(name)?.[1];
        if (pid === undefined) continue;
        const path = join(targetDbDir, name);
        try {
            if (isTempOwnerGone(Number(pid), lstatSync(path).mtimeMs)) {
                rmSync(path, { recursive: true });
            }
        } catch (error) {
            log(
                `[magic-context] failed to remove an abandoned storage copy ${path}: ${getErrorMessage(error)}`,
            );
        }
    }
}

/**
 * The tables a store defines. SQLite's own tables are left out: a snapshot drops
 * `sqlite_sequence`, for example, once no table needs it.
 */
function readTableNames(db: Database): string[] {
    const rows = db
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
        )
        .all() as Array<{ name: string }>;
    return rows.map((row) => row.name);
}

function verifySnapshot(snapshotPath: string, expectedTables: string[]): void {
    // Not opened read-only: some SQLite versions check a full-text index with a
    // statement that a read-only connection refuses.
    const snapshot = new Database(snapshotPath);
    try {
        const rows = snapshot.prepare("PRAGMA quick_check").all() as Array<{
            quick_check?: string;
        }>;
        if (rows.length !== 1 || rows[0]?.quick_check !== "ok") {
            throw new Error(
                `the copy failed its check: ${rows[0]?.quick_check ?? "no result from quick_check"}`,
            );
        }
        const present = new Set(readTableNames(snapshot));
        const missing = expectedTables.filter((name) => !present.has(name));
        if (missing.length > 0) {
            throw new Error(`the copy lacks these tables: ${missing.join(", ")}`);
        }
    } finally {
        closeQuietly(snapshot);
    }
}

/**
 * VACUUM INTO leaves the new file in the operating system's cache. Without this
 * a power failure could leave a damaged file under the final name.
 */
function syncFile(path: string): void {
    // Windows flushes a file only through a handle that may write to it.
    const fd = openSync(path, "r+");
    try {
        fsyncSync(fd);
    } finally {
        closeSync(fd);
    }
}

/**
 * Give the finished copy its final name unless something already has that name.
 * Returns false when another process was first.
 */
function publishWithoutReplacing(
    snapshotPath: string,
    targetDbPath: string,
    link: LegacyStoreImportSteps["link"],
): boolean {
    try {
        // A hard link refuses an existing name in one step.
        link(snapshotPath, targetDbPath);
        return true;
    } catch (error) {
        if ((error as NodeJS.ErrnoException).code === "EEXIST") return false;
    }
    // This file system has no hard links. A rename replaces an existing file, so
    // look first.
    if (isPathTaken(targetDbPath)) return false;
    renameSync(snapshotPath, targetDbPath);
    return true;
}

/** The write-ahead log or rollback journal beside a store that holds pages for it. */
function findJournalWithContent(dbPath: string): string | undefined {
    return [`${dbPath}-wal`, `${dbPath}-journal`].find(
        (path) => (lstatSync(path, { throwIfNoEntry: false })?.size ?? 0) > 0,
    );
}

/**
 * Refuse a write-ahead log or rollback journal that is left where the new store
 * will be. SQLite would apply its pages to the new file and damage it. It is not
 * deleted here, because a process that has just published the store may own it.
 */
function assertNoOrphanedJournal(targetDbPath: string): void {
    const path = findJournalWithContent(targetDbPath);
    if (path !== undefined && !isPathTaken(targetDbPath)) {
        throw new Error(
            `${path} belongs to a store that is no longer there; move it to another folder too`,
        );
    }
}

/** SQLite could not open or create a file it needs. Bun names the code, Node gives its number. */
function isSqliteFileAccessError(error: unknown): boolean {
    const { code, errcode } = error as { code?: unknown; errcode?: unknown };
    return (
        (typeof code === "string" && /^SQLITE_(?:CANTOPEN|READONLY)(?:_|$)/.test(code)) ||
        (typeof errcode === "number" && [8, 14].includes(errcode & 0xff))
    );
}

function readLegacyStore(legacyDb: Database): { legacyDb: Database; tables: string[] } {
    try {
        return { legacyDb, tables: readTableNames(legacyDb) };
    } catch (error) {
        closeQuietly(legacyDb);
        throw error;
    }
}

/**
 * Open the old store and read its table names. Even to read a store in WAL mode,
 * SQLite creates companion files beside it when they are missing, which fails in a
 * folder that can't be written to. Immutable mode needs no such files, but it also
 * ignores what a log or journal holds, so it is used only when neither holds
 * anything.
 */
function openLegacyStore(
    legacyDbPath: string,
    busyTimeoutMs: number,
): { legacyDb: Database; tables: string[] } {
    try {
        const legacyDb = new Database(legacyDbPath, { fileMustExist: true });
        legacyDb.exec(`PRAGMA busy_timeout=${busyTimeoutMs}`);
        return readLegacyStore(legacyDb);
    } catch (error) {
        if (!isSqliteFileAccessError(error)) throw error;
        if (findJournalWithContent(legacyDbPath) !== undefined) throw error;
        try {
            return readLegacyStore(openImmutableDatabase(legacyDbPath));
        } catch {
            // The first error says what is wrong with the file or its folder.
            throw error;
        }
    }
}

function copyLegacyStore(
    legacyDbPath: string,
    targetDbPath: string,
    busyTimeoutMs: number,
    steps: LegacyStoreImportSteps,
): void {
    assertNoOrphanedJournal(targetDbPath);
    const targetDbDir = dirname(targetDbPath);
    const snapshotPath = join(
        targetDbDir,
        `${basename(targetDbPath)}.importing-${process.pid}.${randomBytes(6).toString("hex")}.tmp`,
    );
    const { legacyDb, tables } = openLegacyStore(legacyDbPath, busyTimeoutMs);
    try {
        // A file without tables holds no data. It is what a first start leaves when
        // it stops before it creates the schema.
        if (tables.length === 0) {
            log(`[magic-context] legacy plugin storage ${legacyDbPath} is empty; nothing to copy`);
            return;
        }
        // SQLite accepts an empty file as the destination, and creating it first
        // makes it private from the first byte.
        writeStorageFileSync(snapshotPath, new Uint8Array(), { flag: "wx" });
        steps.writeSnapshot(legacyDb, snapshotPath);
        verifySnapshot(snapshotPath, tables);
        syncFile(snapshotPath);
        if (!publishWithoutReplacing(snapshotPath, targetDbPath, steps.link)) {
            log(
                `[magic-context] another process created ${targetDbPath} first; dropped this copy of the legacy plugin storage`,
            );
            return;
        }
        // Windows can't flush a folder. A lost name only means another copy at the
        // next start.
        if (process.platform !== "win32") {
            try {
                syncStorageDirectorySync(targetDbDir);
            } catch (error) {
                log(
                    `[magic-context] failed to flush the storage folder ${targetDbDir}: ${getErrorMessage(error)}`,
                );
            }
        }
    } finally {
        closeQuietly(legacyDb);
        for (const suffix of ["", "-journal", "-wal", "-shm"]) {
            try {
                rmSync(`${snapshotPath}${suffix}`, { force: true });
            } catch (error) {
                // The store itself is in place or the original error is on its way.
                // A later start removes the leftover.
                log(
                    `[magic-context] failed to remove the temporary storage copy ${snapshotPath}${suffix}: ${getErrorMessage(error)}`,
                );
            }
        }
    }
}

/** Failed copies by target path, so that one process doesn't repeat a long copy on every retry. */
const failedImports = new Map<string, Error>();

/** Forget earlier failures. A process that closes and opens storage again starts over. */
export function resetFailedLegacyImports(): void {
    failedImports.clear();
}

/**
 * Copy the OpenCode-only store that older versions used to the shared location,
 * as one consistent and checked file that appears there complete or not at all.
 * The caller has seen that the target doesn't exist.
 *
 * Throws when no good copy can be made. The caller must then not create a store:
 * an empty one would hide the old data from every later start.
 */
export function importLegacyStore(
    legacyDbPath: string,
    targetDbPath: string,
    busyTimeoutMs: number,
    steps: LegacyStoreImportSteps = defaultSteps,
): void {
    const earlierFailure = failedImports.get(targetDbPath);
    if (earlierFailure) throw earlierFailure;
    try {
        copyLegacyStore(legacyDbPath, targetDbPath, busyTimeoutMs, steps);
    } catch (cause) {
        const failure = new Error(
            `the old Magic Context data in ${legacyDbPath} could not be copied to ${targetDbPath}: ${getErrorMessage(cause)}. Nothing was lost: the old file is still in its place, and the copy is tried again at the next start. To go on without the old data, move ${legacyDbPath} to another folder`,
            { cause },
        );
        if (isTransientSqliteError(cause)) {
            // Hosts retry a busy database soon and recognize it by this code. Another
            // process releases its lock on its own, so this failure isn't kept.
            Object.assign(failure, { code: "SQLITE_BUSY" });
        } else {
            failedImports.set(targetDbPath, failure);
        }
        throw failure;
    }
}

/**
 * Copy the embedding model cache of the old store, so that the model isn't
 * downloaded again. A failure is only logged. The folder appears under its final
 * name when it is complete: a partial one would be taken for the whole model at
 * every later start. A folder that is there already stays as it is.
 */
export function importLegacyModelCache(legacyModelsPath: string, targetModelsPath: string): void {
    if (!existsSync(legacyModelsPath) || isPathTaken(targetModelsPath)) return;
    const tempPath = join(
        dirname(targetModelsPath),
        `${basename(targetModelsPath)}.importing-${process.pid}.${randomBytes(6).toString("hex")}.tmp`,
    );
    try {
        copyStorageTreeSync(legacyModelsPath, tempPath);
        // Fails when another process has finished its copy in the meantime.
        renameSync(tempPath, targetModelsPath);
    } catch (error) {
        log("[magic-context] failed to copy embedding model cache:", getErrorMessage(error));
    } finally {
        try {
            rmSync(tempPath, { recursive: true, force: true });
        } catch (error) {
            log(
                `[magic-context] failed to remove the temporary storage copy ${tempPath}: ${getErrorMessage(error)}`,
            );
        }
    }
}
