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

import { afterEach, describe, expect, it } from "bun:test";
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
