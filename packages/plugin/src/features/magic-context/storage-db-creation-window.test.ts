/// <reference types="bun-types" />

// The first creation of a store is not one transaction: the opener creates its
// tables one statement at a time and then commits each migration on its own.
// For that length of time another process sees a store that holds tables and a
// version below its own, which is a used store, so the live-process migration
// guard runs for it. These tests pin what follows, as a stated limit:
//
// - A process that arrives while another is creating the store is refused once
//   while a live Pi host is counted, and opens on its next attempt after the
//   creation finishes. The final store equals one a single process created.
// - A creation cut short by a crash leaves the same state. It stays guarded,
//   with the same refusal and the same probes as any other used store, and the
//   next open with no live host finishes it to the same store.
//
// The creator is a real child process (__tests__/new-store-open.fixture.ts)
// paused inside one migration's write transaction by a stdin byte, so every
// order here is forced and nothing depends on elapsed time. The opener under
// test runs in this process with the process list injected, so a Pi or Oh My Pi
// session that happens to run on the machine cannot change the result.

import { afterEach, describe, expect, it } from "bun:test";
import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";
import type { execFileSync } from "node:child_process";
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
import { Database } from "../../shared/sqlite";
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

const FIXTURE = join(import.meta.dir, "__tests__", "new-store-open.fixture.ts");

/** A live Pi harness as the synchronous process-list probe sees it. */
const PI_PROCESS_LIST = " 41001 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n";
/** The same harness as the asynchronous probe sees it. */
const PI_PROCESS_LIST_WITH_START =
    " 41001     1 Thu Jan  1 12:00:00 2026 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n";

const tempDirs: string[] = [];
const children: Creator[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;
const originalTestDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;

interface CreatorRecord {
    event: string;
    version?: number | null;
    refusal?: unknown;
    error?: string | null;
}

interface Creator {
    proc: ChildProcessWithoutNullStreams;
    next(): Promise<CreatorRecord>;
    closed: Promise<unknown[]>;
}

/**
 * The shared store under a throwaway XDG data home. With XDG_DATA_HOME set, the
 * guard treats this path as the default shared database, where it counts every
 * live Pi process on the machine.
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

/**
 * Start a first creator of the store in `storageDir` that pauses at the start
 * of migration `pauseInMigration`, holding its write transaction. Its
 * environment is built from scratch in a throwaway home.
 */
function startCreator(storageDir: string, pauseInMigration: number): Creator {
    const home = createTestTempDirFromPath(join(tmpdir(), "storage-creator-home-"));
    tempDirs.push(home);
    const proc = spawn(process.execPath, [FIXTURE, "create"], {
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
            NEW_STORE_FIXTURE_PAUSE_IN_MIGRATION: String(pauseInMigration),
        },
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
    });
    let stderr = "";
    proc.stderr.on("data", (chunk: Buffer) => {
        stderr += chunk.toString();
    });
    const records = createInterface({ input: proc.stdout })[Symbol.asyncIterator]();
    const creator: Creator = {
        proc,
        closed: once(proc, "close"),
        async next() {
            const { value, done } = await records.next();
            if (done) throw new Error(`the creator ended without a record; stderr:\n${stderr}`);
            return JSON.parse(value) as CreatorRecord;
        },
    };
    children.push(creator);
    return creator;
}

/** Inject the process list (one live Pi host, or none) and count every probe. */
function armProcessList(livePiHost: boolean): { processList: number; asyncProcessList: number } {
    const counts = { processList: 0, asyncProcessList: 0 };
    __resetRpcIdentityTestHooks();
    __setRpcIdentityTestHooks({
        platform: "linux",
        processListExecFileSync: (() => {
            counts.processList++;
            return livePiHost ? PI_PROCESS_LIST : "";
        }) as typeof execFileSync,
    });
    __setAsyncProcessProbeForTests(async () => {
        counts.asyncProcessList++;
        return livePiHost ? PI_PROCESS_LIST_WITH_START : "";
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

/** Tables in the store other than SQLite's own, the migration ledger included. */
function countOwnTables(db: Database): number {
    return (
        db
            .prepare(
                "SELECT COUNT(*) AS n FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )
            .get() as { n: number }
    ).n;
}

/** What a correct first creation fixes: schema, migration rows, row counts, integrity. */
function describeStore(dbPath: string): unknown {
    return readOnly(dbPath, (db) => {
        const tables = (
            db
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                )
                .all() as { name: string }[]
        ).map((row) => row.name);
        return {
            schema: db
                .prepare(
                    "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
                )
                .all(),
            migrations: db.prepare("SELECT version FROM schema_migrations ORDER BY version").all(),
            rows: Object.fromEntries(
                tables.map((name) => [
                    name,
                    (db.prepare(`SELECT COUNT(*) AS n FROM "${name}"`).get() as { n: number }).n,
                ]),
            ),
            integrity: db.prepare("PRAGMA integrity_check").get(),
        };
    });
}

/** A store created by this process alone, with nothing else alive. */
async function referenceStore(): Promise<unknown> {
    await closeDatabase();
    const dbPath = useTempDataHome("storage-creation-reference-");
    armProcessList(false);
    expect(openDatabase()).not.toBeNull();
    await closeDatabase();
    return describeStore(dbPath);
}

function refusalAt(persistedVersion: number) {
    return {
        persistedVersion,
        supportedVersion: LATEST_SUPPORTED_VERSION,
        serverPids: [41001],
        blockingProcesses: [{ kind: "Pi", pid: 41001 }],
    };
}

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

// Pausing in migration 1 leaves the creator's tables and an empty ledger
// (version 0); pausing in migration 2 leaves migration 1 committed (version 1).
const creationPoints = [
    { name: "its tables exist and no migration is committed", pauseInMigration: 1 },
    { name: "its first migration is committed", pauseInMigration: 2 },
] as const;

describe.skipIf(process.platform === "win32")(
    "a process that arrives while another is creating the store",
    () => {
        for (const point of creationPoints) {
            for (const opener of ["synchronous", "asynchronous"] as const) {
                it(`#given a creator paused where ${point.name} and a live Pi host #when the ${opener} opener arrives #then it is refused once and opens on its next attempt`, async () => {
                    const dbPath = useTempDataHome("storage-creation-arrival-");
                    const creator = startCreator(dirname(dbPath), point.pauseInMigration);
                    expect(await creator.next()).toMatchObject({
                        event: "paused-in-migration",
                        version: point.pauseInMigration,
                    });
                    const persisted = point.pauseInMigration - 1;
                    expect(readOnly(dbPath, getPersistedSchemaVersion)).toBe(persisted);
                    expect(readOnly(dbPath, countOwnTables)).toBeGreaterThan(1);

                    armProcessList(true);
                    const open = () =>
                        opener === "synchronous" ? openDatabase() : openDatabaseAsync();
                    expect(await open()).toBeNull();
                    expect(getMigrationOnOpenRefusal()).toEqual(refusalAt(persisted));

                    creator.proc.stdin.write("m");
                    expect(await creator.next()).toMatchObject({
                        event: "open-result",
                        version: LATEST_SUPPORTED_VERSION,
                        refusal: null,
                        error: null,
                    });
                    // The live Pi host is still counted; the store is now at
                    // this build's version, so the guard has nothing to check.
                    expect(await open()).not.toBeNull();
                    expect(getMigrationOnOpenRefusal()).toBeNull();

                    creator.proc.stdin.end("q");
                    expect(await creator.closed).toEqual([0, null]);
                    await closeDatabase();
                    const created = describeStore(dbPath);
                    expect(created).toMatchObject({ integrity: { integrity_check: "ok" } });
                    expect(created).toEqual(await referenceStore());
                }, 60_000);
            }
        }
    },
);

// Killed inside migration 1 the store keeps its tables and an empty ledger;
// killed inside migration 11 it keeps migrations 1 to 10.
const killPoints = [
    { name: "before its first migration committed", killInMigration: 1 },
    { name: "between its tenth and eleventh migration", killInMigration: 11 },
] as const;

describe.skipIf(process.platform === "win32")("a first creation cut short by a crash", () => {
    for (const point of killPoints) {
        it(`#given a creator killed ${point.name} #then both openers refuse while a Pi host is live, and the next open with none finishes the store`, async () => {
            const dbPath = useTempDataHome("storage-creation-killed-");
            const creator = startCreator(dirname(dbPath), point.killInMigration);
            expect(await creator.next()).toMatchObject({
                event: "paused-in-migration",
                version: point.killInMigration,
            });
            creator.proc.kill("SIGKILL");
            expect(await creator.closed).toEqual([null, "SIGKILL"]);
            const persisted = point.killInMigration - 1;
            expect(readOnly(dbPath, getPersistedSchemaVersion)).toBe(persisted);
            expect(readOnly(dbPath, countOwnTables)).toBeGreaterThan(1);

            const syncCounts = armProcessList(true);
            expect(openDatabase()).toBeNull();
            expect(getMigrationOnOpenRefusal()).toEqual(refusalAt(persisted));
            expect(syncCounts).toEqual({ processList: 3, asyncProcessList: 0 });

            const asyncCounts = armProcessList(true);
            expect(await openDatabaseAsync()).toBeNull();
            expect(getMigrationOnOpenRefusal()).toEqual(refusalAt(persisted));
            expect(asyncCounts).toEqual({ processList: 0, asyncProcessList: 1 });
            expect(readOnly(dbPath, getPersistedSchemaVersion)).toBe(persisted);

            armProcessList(false);
            expect(openDatabase()).not.toBeNull();
            expect(getMigrationOnOpenRefusal()).toBeNull();
            await closeDatabase();
            const finished = describeStore(dbPath);
            expect(finished).toMatchObject({ integrity: { integrity_check: "ok" } });
            expect(finished).toEqual(await referenceStore());
        }, 60_000);
    }
});
