/// <reference types="bun-types" />

// A store counts as new only when its "no tables" reading was taken while the
// opener held the store's write lock. An unlocked reading sees committed state
// only: another connection may hold freshly created tables and rows in a write
// transaction it has not committed yet. These tests pin three things:
//
// - An older build's writer that commits between the unlocked reading and the
//   locked one is seen by the locked reading: the store takes the guarded path
//   and is refused while that writer lives, and the writer keeps working on its
//   own schema. Both openers, WAL and rollback-journal mode.
// - When the write lock cannot be had in the opener's own lock wait (at boot,
//   or inside a transform pass, the per-turn message transform where the SQLite
//   wrapper gives a write lock a shorter wait), the store is
//   treated as used: the guarded path decides, with exactly the refusal any
//   used store at version 0 gets, and no lock error escapes the opener.
// - A busy reading is not remembered: once the writer is gone the next open
//   reads again and creates the store without probing.
//
// Every order is forced by stdin bytes or by holding a transaction open; no
// result depends on elapsed time. A busy lock is made immediate with a zero
// lock wait, never waited out.

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import type { execFileSync } from "node:child_process";
import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";
import {
    __resetRpcIdentityTestHooks,
    __setAsyncProcessProbeForTests,
    __setRpcIdentityTestHooks,
} from "../../shared/rpc-utils";
import { Database, guardSqliteTransformPass, withSqliteTransformPass } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import {
    __resetRpcDiscoveryFsForTests,
    __resetSchemaFenceStateForTests,
    __setNewStoreReadingHookForTests,
    closeDatabase,
    getMigrationOnOpenRefusal,
    getPersistedSchemaVersion,
    LATEST_SUPPORTED_VERSION,
    openDatabase,
    openDatabaseAsync,
} from "./storage-db";

const FIXTURE = join(import.meta.dir, "__tests__", "uncommitted-writer.fixture.ts");

const PRE_LEDGER_SQL = `
    CREATE TABLE session_notes (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL,
        content TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE smart_notes (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        project_path TEXT NOT NULL,
        content TEXT NOT NULL,
        surface_condition TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    INSERT INTO session_notes(session_id, content, created_at) VALUES ('legacy-session', 'keep session', 1);
`;

const tempDirs: string[] = [];
const children: Child[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;
const originalTestDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;

interface ChildRecord {
    pid: number;
    event: string;
    [key: string]: unknown;
}

interface Child {
    proc: ChildProcessWithoutNullStreams;
    next(): Promise<ChildRecord>;
    closed: Promise<unknown[]>;
}

/**
 * The shared store under a throwaway XDG data home, which the guard treats as
 * the default shared database: it counts every live Pi process on the machine.
 */
function useTempDataHome(prefix: string): string {
    const dataHome = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempDirs.push(dataHome);
    process.env.XDG_DATA_HOME = dataHome;
    process.env.MAGIC_CONTEXT_TEST_DATA_DIR = dataHome;
    const dbPath = join(dataHome, "cortexkit", "magic-context", "context.db");
    mkdirSync(dirname(dbPath), { recursive: true });
    return dbPath;
}

/** Start a fixture child on the store in `storageDir`, in a throwaway home. */
function start(
    role: "old-writer" | "opener",
    storageDir: string,
    env: Record<string, string>,
): Child {
    const home = createTestTempDirFromPath(join(tmpdir(), `storage-${role}-home-`));
    tempDirs.push(home);
    const proc = spawn(process.execPath, [FIXTURE, role], {
        cwd: home,
        env: {
            PATH: process.env.PATH ?? "",
            HOME: home,
            TMPDIR: home,
            XDG_CONFIG_HOME: join(home, "config"),
            XDG_DATA_HOME: join(home, "data"),
            XDG_STATE_HOME: join(home, "state"),
            XDG_RUNTIME_DIR: join(home, "runtime"),
            OPENCODE_DB: join(home, "opencode.db"),
            MAGIC_CONTEXT_STORAGE_DIR: storageDir,
            MAGIC_CONTEXT_LOG_PATH: join(home, "magic-context.log"),
            ...env,
        },
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
    });
    let stderr = "";
    proc.stderr.on("data", (chunk: Buffer) => {
        stderr += chunk.toString();
    });
    const records = createInterface({ input: proc.stdout })[Symbol.asyncIterator]();
    const child: Child = {
        proc,
        closed: once(proc, "close"),
        async next() {
            const { value, done } = await records.next();
            if (done) throw new Error(`${role} ended without a record; stderr:\n${stderr}`);
            return JSON.parse(value) as ChildRecord;
        },
    };
    children.push(child);
    return child;
}

/** Inject a process list that shows one live Pi harness, PID 41001, and count each probe. */
function armLivePiProcess(): { processList: number; asyncProcessList: number } {
    const counts = { processList: 0, asyncProcessList: 0 };
    __setRpcIdentityTestHooks({
        platform: "linux",
        processListExecFileSync: (() => {
            counts.processList++;
            return " 41001 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n";
        }) as typeof execFileSync,
    });
    __setAsyncProcessProbeForTests(async () => {
        counts.asyncProcessList++;
        return " 41001     1 Thu Jan  1 12:00:00 2026 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n";
    });
    return counts;
}

function readOnly<T>(dbPath: string, read: (db: Database) => T): T {
    const db = new Database(dbPath, { readonly: true });
    try {
        return read(db);
    } finally {
        closeQuietly(db);
    }
}

function tableNames(db: Database): string[] {
    return (
        db
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .all() as { name: string }[]
    ).map((row) => row.name);
}

/** The refusal a used store at version 0 gets while the injected Pi harness is live. */
const PI_REFUSAL_AT_ZERO = {
    persistedVersion: 0,
    supportedVersion: LATEST_SUPPORTED_VERSION,
    serverPids: [41001],
    blockingProcesses: [{ kind: "Pi", pid: 41001 }],
};

const OPENERS = ["synchronous", "asynchronous"] as const;
const JOURNALS = ["WAL", "DELETE"] as const;

afterEach(async () => {
    for (const child of children.splice(0)) {
        // Only children this file started are on this list.
        if (!child.proc.stdin.writableEnded) child.proc.stdin.end();
        if (child.proc.exitCode === null && child.proc.signalCode === null) child.proc.kill();
        await child.closed;
    }
    await closeDatabase();
    __setNewStoreReadingHookForTests(null);
    __resetRpcDiscoveryFsForTests();
    __resetSchemaFenceStateForTests();
    __resetRpcIdentityTestHooks();
    __setAsyncProcessProbeForTests();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;
    if (originalTestDataDir === undefined) delete process.env.MAGIC_CONTEXT_TEST_DATA_DIR;
    else process.env.MAGIC_CONTEXT_TEST_DATA_DIR = originalTestDataDir;
    for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

describe.skipIf(process.platform === "win32")(
    "an older build's writer that commits its first tables between the two readings",
    () => {
        for (const journal of JOURNALS) {
            for (const opener of OPENERS) {
                it(`#given ${journal} mode #when the ${opener} opener's locked reading follows the commit #then the store is guarded, refused while the writer lives, and the writer keeps its schema`, async () => {
                    const dbPath = useTempDataHome("storage-uncommitted-writer-");
                    const storageDir = dirname(dbPath);
                    const writer = start("old-writer", storageDir, {
                        NEW_STORE_FIXTURE_JOURNAL: journal,
                    });
                    expect((await writer.next()).event).toBe("writer-holding");
                    const writerPid = writer.proc.pid as number;

                    const arriving = start("opener", storageDir, {
                        NEW_STORE_FIXTURE_PI_PIDS: String(writerPid),
                        ...(opener === "asynchronous" ? { NEW_STORE_FIXTURE_ASYNC: "1" } : {}),
                    });
                    // The unlocked reading saw no committed table.
                    expect((await arriving.next()).event).toBe("paused-between-readings");

                    writer.proc.stdin.write("c");
                    expect((await writer.next()).event).toBe("writer-committed");
                    arriving.proc.stdin.write("m");

                    expect(await arriving.next()).toMatchObject({
                        event: "open-result",
                        version: null,
                        error: null,
                        refusal: {
                            persistedVersion: 0,
                            supportedVersion: LATEST_SUPPORTED_VERSION,
                            serverPids: [writerPid],
                            blockingProcesses: [{ kind: "Pi", pid: writerPid }],
                        },
                        probes:
                            opener === "synchronous"
                                ? { processList: 3, asyncProcessList: 0 }
                                : { processList: 0, asyncProcessList: 1 },
                    });
                    expect(await arriving.closed).toEqual([0, null]);

                    // The writer's schema was not migrated under it.
                    writer.proc.stdin.write("w");
                    expect(await writer.next()).toMatchObject({ event: "old-write", error: null });
                    writer.proc.stdin.end("q");
                    expect(await writer.closed).toEqual([0, null]);
                    expect(readOnly(dbPath, getPersistedSchemaVersion)).toBe(0);
                    expect(readOnly(dbPath, tableNames)).toEqual(["session_notes", "smart_notes"]);
                    expect(
                        readOnly(
                            dbPath,
                            (db) =>
                                (
                                    db.prepare("SELECT COUNT(*) AS n FROM session_notes").get() as {
                                        n: number;
                                    }
                                ).n,
                        ),
                    ).toBe(2);
                }, 60_000);
            }
        }
    },
);

/** Hold the first old-shaped tables and a row in an open write transaction. */
function holdUncommittedTables(dbPath: string, journal: string): Database {
    const writer = new Database(dbPath);
    writer.exec(`PRAGMA journal_mode=${journal}`);
    writer.exec("BEGIN IMMEDIATE");
    writer.exec(PRE_LEDGER_SQL);
    return writer;
}

function releaseWriter(writer: Database): void {
    writer.exec("ROLLBACK");
    closeQuietly(writer);
}

describe("a store whose write lock is busy at the reading", () => {
    for (const journal of JOURNALS) {
        for (const opener of OPENERS) {
            it(`#given ${journal} mode, a writer holding uncommitted tables and a live Pi process #when the ${opener} opener finds the lock busy at boot #then the guarded path refuses as for any used store, and the next open after the writer is gone creates the store`, async () => {
                const dbPath = useTempDataHome("storage-busy-reading-");
                const writer = holdUncommittedTables(dbPath, journal);
                const open = () =>
                    opener === "synchronous"
                        ? openDatabase({ busyTimeoutMs: 0 })
                        : openDatabaseAsync({ busyTimeoutMs: 0 });
                try {
                    const counts = armLivePiProcess();
                    expect(await open()).toBeNull();
                    expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
                    expect(counts).toEqual(
                        opener === "synchronous"
                            ? { processList: 3, asyncProcessList: 0 }
                            : { processList: 0, asyncProcessList: 1 },
                    );
                } finally {
                    releaseWriter(writer);
                }

                // Nothing about the busy reading was kept: this open reads again.
                const counts = armLivePiProcess();
                expect(await open()).not.toBeNull();
                expect(getMigrationOnOpenRefusal()).toBeNull();
                expect(counts).toEqual({ processList: 0, asyncProcessList: 0 });
                await closeDatabase();
                expect(readOnly(dbPath, getPersistedSchemaVersion)).toBe(LATEST_SUPPORTED_VERSION);
            });
        }
    }

    for (const opener of OPENERS) {
        it(`#given a writer holding uncommitted tables and a live Pi process #when the ${opener} opener runs inside a transform pass with no lock wait left #then the guarded path refuses as for any used store and no lock error escapes`, async () => {
            const dbPath = useTempDataHome("storage-busy-reading-pass-");
            const writer = holdUncommittedTables(dbPath, "DELETE");
            const openInPass = () =>
                withSqliteTransformPass(async () => {
                    // The pass's remaining budget is zero, so the wrapper's
                    // short writer acquisition fails at once on a held lock.
                    guardSqliteTransformPass({ assert() {}, remainingMs: () => 0 });
                    return opener === "synchronous" ? openDatabase() : await openDatabaseAsync();
                });
            try {
                const counts = armLivePiProcess();
                expect(await openInPass()).toBeNull();
                expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
                expect(counts).toEqual(
                    opener === "synchronous"
                        ? { processList: 3, asyncProcessList: 0 }
                        : { processList: 0, asyncProcessList: 1 },
                );
            } finally {
                releaseWriter(writer);
            }

            const counts = armLivePiProcess();
            expect(await openInPass()).not.toBeNull();
            expect(getMigrationOnOpenRefusal()).toBeNull();
            expect(counts).toEqual({ processList: 0, asyncProcessList: 0 });
        });
    }
});

// In rollback-journal mode a writer whose COMMIT fails keeps a lock that shuts
// out new readers until it retries. If that happens while the opener waits for
// the write lock, the asynchronous opener's repeated reading after its process
// probe finds the store busy too. That must still give the guarded refusal, not
// an escaping "database is locked" error. Here a third connection's read makes
// the writer's COMMIT fail at the point where the opener would take the lock;
// with a zero lock wait every step is immediate.
describe("a writer whose commit fails while the opener waits for the write lock", () => {
    for (const opener of OPENERS) {
        it(`#given rollback-journal mode, a writer holding uncommitted tables and a live Pi process #when the writer's commit fails before the ${opener} opener takes the lock #then the guarded path refuses, no lock error escapes, and the writer commits afterwards`, async () => {
            const dbPath = useTempDataHome("storage-failed-commit-");
            const writer = holdUncommittedTables(dbPath, "DELETE");
            writer.exec("PRAGMA busy_timeout=0");
            const reader = new Database(dbPath);
            let commitError: string | null = null;
            __setNewStoreReadingHookForTests(() => {
                if (commitError !== null) return;
                reader.exec("BEGIN");
                reader.prepare("SELECT COUNT(*) FROM sqlite_master").get();
                try {
                    writer.exec("COMMIT");
                    commitError = "";
                } catch (error) {
                    commitError = error instanceof Error ? error.message : String(error);
                }
                reader.exec("COMMIT");
            });
            try {
                const counts = armLivePiProcess();
                const opened =
                    opener === "synchronous"
                        ? openDatabase({ busyTimeoutMs: 0 })
                        : await openDatabaseAsync({ busyTimeoutMs: 0 });
                expect(commitError).toMatch(/locked/);
                expect(opened).toBeNull();
                expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
                expect(counts).toEqual(
                    opener === "synchronous"
                        ? { processList: 3, asyncProcessList: 0 }
                        : { processList: 0, asyncProcessList: 1 },
                );
                // The writer's transaction is still open; its retried commit and
                // its next write to its own tables both work.
                writer.exec("COMMIT");
                writer
                    .prepare(
                        "INSERT INTO session_notes(session_id, content, created_at) VALUES ('after', 'kept', 2)",
                    )
                    .run();
            } finally {
                closeQuietly(reader);
                if (writer.inTransaction) writer.exec("ROLLBACK");
                closeQuietly(writer);
            }
            expect(readOnly(dbPath, getPersistedSchemaVersion)).toBe(0);
            expect(readOnly(dbPath, tableNames)).toEqual(["session_notes", "smart_notes"]);
        });
    }
});

const OTHER_TABLE_READING =
    "SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name <> 'schema_migrations'";
const VERSION_READ =
    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'";

interface ReadingState {
    /** `BEGIN IMMEDIATE` attempts so far, failed ones included. */
    lockAttempts: number;
    /** Whether the reading currently holds the write lock. */
    locked: boolean;
}

/**
 * Make chosen statements fail while the opener reads the store. `decide` sees
 * each `BEGIN IMMEDIATE` and each prepared statement's SQL, with the reading's
 * state, and returns the error to throw instead of running it, or null.
 */
function failStatements(decide: (sql: string, state: ReadingState) => Error | null): () => void {
    const state: ReadingState = { lockAttempts: 0, locked: false };
    const exec = Database.prototype.exec;
    const prepare = Database.prototype.prepare;
    const execSpy = spyOn(Database.prototype, "exec").mockImplementation(function (
        this: Database,
        sql: string,
    ) {
        if (sql === "BEGIN IMMEDIATE") {
            state.lockAttempts++;
            const error = decide(sql, state);
            if (error) throw error;
            const result = exec.call(this, sql);
            state.locked = true;
            return result;
        }
        if (sql === "ROLLBACK") state.locked = false;
        return exec.call(this, sql);
    } as typeof exec);
    const prepareSpy = spyOn(Database.prototype, "prepare").mockImplementation(function (
        this: Database,
        sql: string,
    ) {
        const error = decide(sql, state);
        if (error) throw error;
        return prepare.call(this, sql);
    } as typeof prepare);
    return () => {
        execSpy.mockRestore();
        prepareSpy.mockRestore();
    };
}

function busyError(): Error {
    return Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" });
}

async function openWith(opener: (typeof OPENERS)[number]): Promise<Database | null> {
    // async, so a synchronous opener's throw becomes a rejection like the other's.
    return opener === "synchronous"
        ? openDatabase({ busyTimeoutMs: 0 })
        : await openDatabaseAsync({ busyTimeoutMs: 0 });
}

describe("a store that is busy anywhere in the guard's reading", () => {
    for (const opener of OPENERS) {
        it(`#given a store with no tables and a live Pi process #when the ${opener} opener's unlocked reading finds the store busy #then the guarded path refuses and no error escapes`, async () => {
            useTempDataHome("storage-busy-unlocked-");
            const counts = armLivePiProcess();
            const restore = failStatements((sql, state) =>
                state.lockAttempts === 0 && sql.startsWith(OTHER_TABLE_READING)
                    ? busyError()
                    : null,
            );
            try {
                expect(await openWith(opener)).toBeNull();
            } finally {
                restore();
            }
            expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
            expect(counts).toEqual(
                opener === "synchronous"
                    ? { processList: 3, asyncProcessList: 0 }
                    : { processList: 0, asyncProcessList: 1 },
            );
        });

        it(`#given a store with no tables and a live Pi process #when the ${opener} opener's reading under the write lock finds the store busy #then the lock is released, the guarded path refuses and no error escapes`, async () => {
            const dbPath = useTempDataHome("storage-busy-locked-");
            const counts = armLivePiProcess();
            const restore = failStatements((sql, state) =>
                state.locked && sql.startsWith(OTHER_TABLE_READING) ? busyError() : null,
            );
            try {
                expect(await openWith(opener)).toBeNull();
            } finally {
                restore();
            }
            expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
            expect(counts).toEqual(
                opener === "synchronous"
                    ? { processList: 3, asyncProcessList: 0 }
                    : { processList: 0, asyncProcessList: 1 },
            );
            expect(readOnly(dbPath, tableNames)).toEqual([]);
        });

        it(`#given a store with no tables and a live Pi process #when the ${opener} opener's lock attempt fails with an error that is not a busy lock #then the store is reported unavailable before any process probe`, async () => {
            useTempDataHome("storage-lock-io-error-");
            const counts = armLivePiProcess();
            const restore = failStatements((sql) =>
                sql === "BEGIN IMMEDIATE"
                    ? Object.assign(new Error("injected disk I/O error"), {
                          code: "SQLITE_IOERR",
                      })
                    : null,
            );
            try {
                await expect(openWith(opener)).rejects.toThrow(
                    /storage unavailable: injected disk I\/O error/,
                );
            } finally {
                restore();
            }
            expect(getMigrationOnOpenRefusal()).toBeNull();
            expect(counts).toEqual({ processList: 0, asyncProcessList: 0 });
        });
    }

    it("#given a store with no tables and a live Pi process #when the asynchronous opener's lock is busy and its repeated version read after the process probe is busy too #then the guarded path refuses at the version first read and no error escapes", async () => {
        useTempDataHome("storage-busy-reread-");
        const counts = armLivePiProcess();
        const restore = failStatements((sql, state) => {
            if (sql === "BEGIN IMMEDIATE" && state.lockAttempts === 1) return busyError();
            return state.lockAttempts === 1 && sql.startsWith(VERSION_READ) ? busyError() : null;
        });
        try {
            expect(await openDatabaseAsync({ busyTimeoutMs: 0 })).toBeNull();
        } finally {
            restore();
        }
        expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
        expect(counts).toEqual({ processList: 0, asyncProcessList: 1 });
    });

    it("#given a writer that commits its tables between the readings and a live Pi process #when the asynchronous opener's repeated version read after the process probe is busy #then the guarded path refuses and no error escapes", async () => {
        const dbPath = useTempDataHome("storage-busy-reread-committed-");
        const writer = holdUncommittedTables(dbPath, "WAL");
        __setNewStoreReadingHookForTests(() => {
            if (writer.inTransaction) writer.exec("COMMIT");
        });
        const counts = armLivePiProcess();
        const restore = failStatements((sql, state) =>
            state.lockAttempts === 1 && !state.locked && sql.startsWith(VERSION_READ)
                ? busyError()
                : null,
        );
        try {
            expect(await openDatabaseAsync({ busyTimeoutMs: 0 })).toBeNull();
        } finally {
            restore();
            closeQuietly(writer);
        }
        expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
        expect(counts).toEqual({ processList: 0, asyncProcessList: 1 });
    });

    // The two version reads below are the ones the openers made before the
    // new-store reading existed; a busy store there is reported unavailable,
    // exactly as it always was.
    it("#given a store with tables and a live Pi process #when the asynchronous opener's repeated version read after the process probe is busy #then the store is reported unavailable as before", async () => {
        const dbPath = useTempDataHome("storage-busy-reread-used-");
        const seed = new Database(dbPath);
        seed.exec(PRE_LEDGER_SQL);
        closeQuietly(seed);
        const counts = armLivePiProcess();
        const restore = failStatements((sql) =>
            counts.asyncProcessList === 1 && sql.startsWith(VERSION_READ) ? busyError() : null,
        );
        try {
            await expect(openDatabaseAsync({ busyTimeoutMs: 0 })).rejects.toThrow(
                /storage unavailable: database is locked/,
            );
        } finally {
            restore();
        }
        expect(getMigrationOnOpenRefusal()).toBeNull();
    });

    it("#given a store with no tables and a live Pi process #when the synchronous opener's guard finds its first version read busy #then the store is reported unavailable as before, before any process probe", async () => {
        useTempDataHome("storage-busy-first-version-");
        const counts = armLivePiProcess();
        let versionReads = 0;
        const restore = failStatements((sql) => {
            if (!sql.startsWith(VERSION_READ)) return null;
            versionReads++;
            // The first version read is the schema fence's; the second is the guard's.
            return versionReads === 2 ? busyError() : null;
        });
        try {
            expect(() => openDatabase({ busyTimeoutMs: 0 })).toThrow(
                /storage unavailable: database is locked/,
            );
        } finally {
            restore();
        }
        expect(counts).toEqual({ processList: 0, asyncProcessList: 0 });
    });

    // The asynchronous opener reads the guard state twice. When the second
    // version read is busy, the first reading may supply the version only if
    // it got as far as checking, under the write lock, whether the store holds
    // no tables. A first reading that stopped at "the store is at the current
    // version" never made that check, so it must not: falling back from it
    // would turn a lock error the opener has always reported into a guard
    // decision, with a process probe it never needed.
    it("a current first reading does not permit fallback when its repeated version read is busy", async () => {
        const dbPath = useTempDataHome("storage-busy-reread-current-");
        expect(openDatabase({ busyTimeoutMs: 0 })).not.toBeNull();
        await closeDatabase();
        const counts = armLivePiProcess();
        let versionReads = 0;
        const restore = failStatements((sql) => {
            if (!sql.startsWith(VERSION_READ)) return null;
            versionReads++;
            // Three version reads in order: the opener's check that the store
            // is not newer than this build supports, the guard's first
            // reading, then the guard's repeated reading (a current store gets
            // no process probe in between).
            return versionReads === 3 ? busyError() : null;
        });
        try {
            await expect(openDatabaseAsync({ busyTimeoutMs: 0 })).rejects.toThrow(
                /storage unavailable: database is locked/,
            );
        } finally {
            restore();
        }
        expect(versionReads).toBe(3);
        expect(getMigrationOnOpenRefusal()).toBeNull();
        expect(counts).toEqual({ processList: 0, asyncProcessList: 0 });
        expect(readOnly(dbPath, getPersistedSchemaVersion)).toBe(LATEST_SUPPORTED_VERSION);
    });
});
