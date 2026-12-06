/// <reference types="bun-types" />

// A store that holds no tables (none at all, or only an empty migration ledger)
// has no schema an older build could be using, so the live-process migration
// guard has nothing to protect and its first open must not look at other
// processes at all: not the Pi process list, not the OpenCode discovery
// records. Every other store below this build's version is guarded exactly as
// before, including the used stores whose upstream version also reads 0. These
// tests count every probe through the guard's own injection points, so a probe
// that runs and happens to find nothing still fails them.

import { afterAll, afterEach, beforeAll, describe, expect, it, spyOn } from "bun:test";
import type { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import { copyFileSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import * as logger from "../../shared/logger";
import {
    __resetRpcIdentityTestHooks,
    __setAsyncProcessProbeForTests,
    __setRpcIdentityTestHooks,
} from "../../shared/rpc-utils";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { runMigrations } from "./migrations";
import {
    __resetRpcDiscoveryFsForTests,
    __resetSchemaFenceStateForTests,
    __setRpcDiscoveryFsForTests,
    closeDatabase,
    getMigrationOnOpenRefusal,
    getPersistedSchemaVersion,
    getUnconfirmedMigrationHolders,
    initializeDatabase,
    LATEST_SUPPORTED_VERSION,
    openDatabase,
    openDatabaseAsync,
} from "./storage-db";

const tempDirs: string[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;
const originalTestDataDir = process.env.MAGIC_CONTEXT_TEST_DATA_DIR;

/** A confirmed Pi harness as the process-list probe sees it (`ps -axo pid=,command=`). */
const PI_PROCESS_LIST = " 41001 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n";

/** The same Pi harness as the asynchronous probe sees it (`ps -axo pid=,ppid=,lstart=,command=`). */
const PI_PROCESS_LIST_WITH_START =
    " 41001     1 Thu Jan  1 12:00:00 2026 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n";

/** When the OpenCode server in a scenario started, as `ps -o lstart=` prints it. */
const OPEN_CODE_PROCESS_START = "Thu Jan  1 12:00:00 2026";
/** The server wrote its discovery record a minute after it started. */
const OPEN_CODE_RECORD_STARTED_AT = Date.parse(OPEN_CODE_PROCESS_START) + 60_000;

/**
 * The shared store under a throwaway XDG data home. With XDG_DATA_HOME set, the
 * guard treats this path as the default shared database, which is the case
 * where it counts every confirmed Pi process on the machine.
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

function readPersistedVersion(dbPath: string): number {
    const db = new Database(dbPath);
    try {
        return getPersistedSchemaVersion(db);
    } finally {
        closeQuietly(db);
    }
}

/** Counts of every way the guard could look at other processes. */
interface ProbeCounts {
    processList: number;
    identity: number;
    discovery: number;
    asyncProcessList: number;
}

/**
 * Arm the probes so that each blocker the scenario names would refuse the open
 * if the guard ran, and count every call.
 */
function armProbes(
    dbPath: string,
    blockers: { pi?: boolean; openCodeServer?: boolean; unreadableRecord?: boolean },
): ProbeCounts {
    const counts: ProbeCounts = { processList: 0, identity: 0, discovery: 0, asyncProcessList: 0 };
    const projectDir = join(dirname(dbPath), "rpc", "other-project");
    if (blockers.openCodeServer || blockers.unreadableRecord)
        mkdirSync(projectDir, { recursive: true });
    if (blockers.openCodeServer) {
        // A live OpenCode server that another process started: this test
        // process's PID with a different instance id, confirmed by the Linux
        // identity probe below.
        writeFileSync(
            join(projectDir, `port-${process.pid}-other.json`),
            JSON.stringify({
                port: 43123,
                pid: process.pid,
                started_at: OPEN_CODE_RECORD_STARTED_AT,
                kind: "OpenCode server",
                instance_id: "other",
            }),
        );
    }
    if (blockers.unreadableRecord) {
        // A fresh record that cannot be parsed: on a used store the guard
        // refuses, because the absence of a live server cannot be proven.
        writeFileSync(join(projectDir, "port-12345.json"), "{not-json");
    }
    __setRpcIdentityTestHooks({
        platform: "linux",
        nowMs: () => 2_000_000,
        readFileSync: ((path: string | URL) => {
            counts.identity++;
            if (String(path) === `/proc/${process.pid}/stat`) {
                return `${process.pid} (opencode) S ${Array.from({ length: 18 }, () => "0").join(" ")} 10000`;
            }
            if (String(path) === "/proc/uptime") return "1000.0 0.0";
            throw new Error(`unexpected identity read: ${String(path)}`);
        }) as typeof fs.readFileSync,
        processListExecFileSync: (() => {
            counts.processList++;
            return blockers.pi ? PI_PROCESS_LIST : "";
        }) as typeof execFileSync,
    });
    __setAsyncProcessProbeForTests(async () => {
        counts.asyncProcessList++;
        return (
            (blockers.pi ? PI_PROCESS_LIST_WITH_START : "") +
            (blockers.openCodeServer
                ? ` ${process.pid}     1 ${OPEN_CODE_PROCESS_START} opencode serve\n`
                : "")
        );
    });
    __setRpcDiscoveryFsForTests({
        readdirSync: ((...args: Parameters<typeof fs.readdirSync>) => {
            counts.discovery++;
            return fs.readdirSync(...args);
        }) as typeof fs.readdirSync,
        readFileSync: ((...args: Parameters<typeof fs.readFileSync>) => {
            counts.discovery++;
            return fs.readFileSync(...args);
        }) as typeof fs.readFileSync,
        statSync: ((...args: Parameters<typeof fs.statSync>) => {
            counts.discovery++;
            return fs.statSync(...args);
        }) as typeof fs.statSync,
    });
    return counts;
}

const NO_PROBES: ProbeCounts = { processList: 0, identity: 0, discovery: 0, asyncProcessList: 0 };

afterEach(() => {
    closeDatabase();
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

const scenarios = [
    { name: "a confirmed Pi process", blockers: { pi: true } },
    { name: "a live OpenCode server record", blockers: { openCodeServer: true } },
    { name: "an unreadable discovery record", blockers: { unreadableRecord: true } },
    {
        name: "a confirmed Pi process, a live OpenCode server record and an unreadable discovery record",
        blockers: { pi: true, openCodeServer: true, unreadableRecord: true },
    },
] as const;

describe("a store that holds no tables is created without the live-process migration guard", () => {
    for (const scenario of scenarios) {
        it(`#given ${scenario.name} #when the synchronous opener creates the store #then it opens without probing`, () => {
            const dbPath = useTempDataHome("storage-new-store-sync-");
            const counts = armProbes(dbPath, scenario.blockers);

            const db = openDatabase();

            expect(db).not.toBeNull();
            expect(readPersistedVersion(dbPath)).toBe(LATEST_SUPPORTED_VERSION);
            expect(getMigrationOnOpenRefusal()).toBeNull();
            expect(getUnconfirmedMigrationHolders()).toBeNull();
            expect(counts).toEqual(NO_PROBES);
        });

        it(`#given ${scenario.name} #when the asynchronous opener creates the store #then it opens without probing`, async () => {
            const dbPath = useTempDataHome("storage-new-store-async-");
            const counts = armProbes(dbPath, scenario.blockers);

            const db = await openDatabaseAsync();

            expect(db).not.toBeNull();
            expect(readPersistedVersion(dbPath)).toBe(LATEST_SUPPORTED_VERSION);
            expect(getMigrationOnOpenRefusal()).toBeNull();
            expect(getUnconfirmedMigrationHolders()).toBeNull();
            expect(counts).toEqual(NO_PROBES);
        });
    }

    it("#given an empty store file that a refused open left behind and another OpenCode server's live record #when a second server opens it #then it opens instead of refusing on that record", async () => {
        // A server refused on a new store (by a Pi process, for example) stays
        // running fail-closed and keeps its discovery record published while the
        // store stays at version 0. A second server started then must not refuse
        // because of that record; otherwise each server's re-probe finds the
        // other one and both stay blocked after the original blocker is gone.
        const dbPath = useTempDataHome("storage-new-store-two-servers-");
        writeFileSync(dbPath, new Uint8Array());
        const counts = armProbes(dbPath, { openCodeServer: true });

        const db = await openDatabaseAsync();

        expect(db).not.toBeNull();
        expect(readPersistedVersion(dbPath)).toBe(LATEST_SUPPORTED_VERSION);
        expect(getMigrationOnOpenRefusal()).toBeNull();
        expect(counts).toEqual(NO_PROBES);
    });

    it("#when the guard is skipped for a store that holds no tables #then one log line names the store and the version it is created at", () => {
        const dbPath = useTempDataHome("storage-new-store-log-");
        armProbes(dbPath, { pi: true });
        const log = spyOn(logger, "log");
        try {
            expect(openDatabase()).not.toBeNull();
            const lines = log.mock.calls
                .map((call) => String(call[0]))
                .filter((line) => line.includes("holds no tables"));
            expect(lines).toEqual([
                `[magic-context] storage: ${dbPath} holds no tables; creating it at upstream migration v${LATEST_SUPPORTED_VERSION} without the live-process migration guard`,
            ]);
        } finally {
            log.mockRestore();
        }
    });

    it("#given a store at upstream version 1 and a confirmed Pi process #when it is opened #then the guard still refuses the upgrade", () => {
        const dbPath = useTempDataHome("storage-new-store-version-one-");
        const seeded = new Database(dbPath);
        seeded.exec(`
            CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY);
            INSERT INTO schema_migrations(version) VALUES (1);
        `);
        closeQuietly(seeded);
        const counts = armProbes(dbPath, { pi: true });

        expect(openDatabase()).toBeNull();
        expect(getMigrationOnOpenRefusal()).toMatchObject({
            persistedVersion: 1,
            supportedVersion: LATEST_SUPPORTED_VERSION,
            serverPids: [41001],
        });
        expect(counts.processList).toBeGreaterThan(0);
        expect(readPersistedVersion(dbPath)).toBe(1);
    });
});

/** The migration ledger as the migration runner creates it. */
const LEDGER_SQL =
    "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, description TEXT NOT NULL, applied_at INTEGER NOT NULL)";

/** A row in the downstream lane (10,000 and above), which reads as upstream version 0. */
const FORK_ROW_SQL = "INSERT INTO schema_migrations VALUES (10000, 'downstream migration', 1)";

/**
 * The schema a store had before the migration ledger existed (before 0.6), with
 * user rows in it. Migration 1 folds both tables into `notes` and drops them, so
 * an old build still attached to this store would fail after the upgrade.
 */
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
        status TEXT NOT NULL DEFAULT 'pending',
        created_session_id TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        last_checked_at INTEGER,
        ready_at INTEGER,
        ready_reason TEXT
    );
    INSERT INTO session_notes(session_id, content, created_at) VALUES ('legacy-session', 'keep session', 1);
    INSERT INTO smart_notes(project_path, content, surface_condition, created_session_id, created_at, updated_at)
        VALUES ('/legacy', 'keep smart', 'always', 'legacy-session', 2, 2);
`;

function runSql(dbPath: string, sql: string): void {
    const db = new Database(dbPath);
    try {
        db.exec(sql);
    } finally {
        closeQuietly(db);
    }
}

function tableNames(dbPath: string): string[] {
    const db = new Database(dbPath, { readonly: true });
    try {
        return (
            db
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .all() as { name: string }[]
        ).map((row) => row.name);
    } finally {
        closeQuietly(db);
    }
}

// A complete store at this build's version with one session row, created once
// without any opener so no probe or guard is involved. Used-store cases copy it
// and then damage or replace its ledger.
let templateDir = "";
let completeStore = "";

beforeAll(() => {
    templateDir = createTestTempDirFromPath(join(tmpdir(), "storage-used-store-template-"));
    completeStore = join(templateDir, "context.db");
    const db = new Database(completeStore);
    try {
        initializeDatabase(db);
        runMigrations(db);
        db.prepare("INSERT INTO session_meta(session_id) VALUES ('used-before-ledger-loss')").run();
        db.exec("PRAGMA journal_mode=DELETE");
    } finally {
        closeQuietly(db);
    }
});

afterAll(() => {
    rmSync(templateDir, { recursive: true, force: true });
});

function copyCompleteStore(dbPath: string, sql?: string): void {
    copyFileSync(completeStore, dbPath);
    if (sql) runSql(dbPath, sql);
}

const storesHoldingNoTables = [
    {
        name: "a file holding only an empty migration ledger",
        seed: LEDGER_SQL,
        tables: ["schema_migrations"],
    },
    {
        // Dropping the last AUTOINCREMENT table leaves SQLite's own
        // sqlite_sequence table behind.
        name: "a file holding only SQLite's own sequence table",
        seed: "CREATE TABLE scratch (id INTEGER PRIMARY KEY AUTOINCREMENT); INSERT INTO scratch DEFAULT VALUES; DROP TABLE scratch",
        tables: ["sqlite_sequence"],
    },
] as const;

describe("a file whose only table is an empty ledger or one of SQLite's own holds no tables and opens without probing", () => {
    for (const store of storesHoldingNoTables) {
        for (const opener of ["synchronous", "asynchronous"] as const) {
            it(`#given ${store.name} and a confirmed Pi process #when the ${opener} opener opens it #then it opens without probing`, async () => {
                const dbPath = useTempDataHome("storage-no-tables-");
                runSql(dbPath, store.seed);
                expect(tableNames(dbPath)).toEqual([...store.tables]);
                const counts = armProbes(dbPath, { pi: true, openCodeServer: true });

                const db = opener === "synchronous" ? openDatabase() : await openDatabaseAsync();

                expect(db).not.toBeNull();
                expect(readPersistedVersion(dbPath)).toBe(LATEST_SUPPORTED_VERSION);
                expect(getMigrationOnOpenRefusal()).toBeNull();
                expect(counts).toEqual(NO_PROBES);
            });
        }
    }

    for (const opener of ["synchronous", "asynchronous"] as const) {
        it(`#given a file holding only a view and a confirmed Pi process #when the ${opener} opener opens it #then it holds no tables, opens without probing and keeps the view`, async () => {
            const dbPath = useTempDataHome("storage-view-only-");
            runSql(dbPath, "CREATE VIEW only_view AS SELECT 1 AS one");
            expect(tableNames(dbPath)).toEqual([]);
            const counts = armProbes(dbPath, { pi: true, openCodeServer: true });

            const db = opener === "synchronous" ? openDatabase() : await openDatabaseAsync();

            expect(db).not.toBeNull();
            expect(readPersistedVersion(dbPath)).toBe(LATEST_SUPPORTED_VERSION);
            expect(counts).toEqual(NO_PROBES);
            expect(db?.prepare("SELECT one FROM only_view").get()).toEqual({ one: 1 });
        });

        // The ledger is a table. A view that merely carries its name is not a
        // ledger, so the file holds no tables and no probe runs; creating the
        // store then fails loudly, because the ledger's name is taken.
        it(`#given a file whose only object is a view named schema_migrations, with a row #when the ${opener} opener opens it #then no probe runs and creation fails on the taken name`, async () => {
            const dbPath = useTempDataHome("storage-ledger-named-view-");
            runSql(dbPath, "CREATE VIEW schema_migrations AS SELECT 94 AS version");
            expect(tableNames(dbPath)).toEqual([]);
            const counts = armProbes(dbPath, { pi: true, openCodeServer: true });

            const open = async () =>
                opener === "synchronous" ? openDatabase() : await openDatabaseAsync();

            await expect(open()).rejects.toThrow("storage unavailable");
            expect(getMigrationOnOpenRefusal()).toBeNull();
            expect(counts).toEqual(NO_PROBES);
        });
    }
});

// Each of these stores reads as upstream version 0 but holds tables, so an
// older build may still have it open. The guard treats it like any other used
// store below this build's version: it refuses, names the live Pi process, and
// reads the process list three times through the synchronous opener (the list
// itself and two walks up this process's parents) or once through the
// asynchronous one. These are the same refusal and probe counts the guard gave
// these stores before stores holding no tables were exempted.
const usedStoresAtVersionZero = [
    {
        name: "a store written before the migration ledger existed, with rows",
        seed: (dbPath: string) => runSql(dbPath, PRE_LEDGER_SQL),
    },
    {
        name: "a store with tables whose ledger holds only a fork's row at 10,000",
        seed: (dbPath: string) =>
            copyCompleteStore(dbPath, `DELETE FROM schema_migrations; ${FORK_ROW_SQL}`),
    },
    {
        name: "a store holding only a ledger with a fork's row at 10,000",
        seed: (dbPath: string) => runSql(dbPath, `${LEDGER_SQL}; ${FORK_ROW_SQL}`),
    },
    {
        name: "a store with tables and an emptied ledger",
        seed: (dbPath: string) => copyCompleteStore(dbPath, "DELETE FROM schema_migrations"),
    },
    {
        name: "a store with tables whose ledger was dropped",
        seed: (dbPath: string) => copyCompleteStore(dbPath, "DROP TABLE schema_migrations"),
    },
] as const;

const PI_REFUSAL_AT_ZERO = {
    persistedVersion: 0,
    supportedVersion: LATEST_SUPPORTED_VERSION,
    serverPids: [41001],
    blockingProcesses: [{ kind: "Pi", pid: 41001 }],
};

const SYNC_PI_REFUSAL_PROBES: ProbeCounts = {
    processList: 3,
    identity: 2,
    discovery: 1,
    asyncProcessList: 0,
};

const ASYNC_PI_REFUSAL_PROBES: ProbeCounts = {
    processList: 0,
    identity: 0,
    discovery: 1,
    asyncProcessList: 1,
};

describe("a used store whose upstream version reads 0 keeps the live-process migration guard", () => {
    for (const store of usedStoresAtVersionZero) {
        for (const opener of ["synchronous", "asynchronous"] as const) {
            it(`#given ${store.name} and a confirmed Pi process #when the ${opener} opener opens it #then it refuses as before`, async () => {
                const dbPath = useTempDataHome("storage-used-zero-");
                store.seed(dbPath);
                const tablesBefore = tableNames(dbPath);
                expect(readPersistedVersion(dbPath)).toBe(0);
                const counts = armProbes(dbPath, { pi: true });

                const db = opener === "synchronous" ? openDatabase() : await openDatabaseAsync();

                expect(db).toBeNull();
                expect(getMigrationOnOpenRefusal()).toEqual(PI_REFUSAL_AT_ZERO);
                expect(counts).toEqual(
                    opener === "synchronous" ? SYNC_PI_REFUSAL_PROBES : ASYNC_PI_REFUSAL_PROBES,
                );
                expect(readPersistedVersion(dbPath)).toBe(0);
                expect(tableNames(dbPath)).toEqual(tablesBefore);
            });
        }
    }

    for (const opener of ["synchronous", "asynchronous"] as const) {
        it(`#given a pre-ledger store opened by explicit path with a live OpenCode server record in its folder #when the ${opener} opener opens it #then it refuses as before`, async () => {
            useTempDataHome("storage-used-zero-explicit-");
            const dbPath = join(
                createTestTempDirFromPath(join(tmpdir(), "storage-explicit-")),
                "context.db",
            );
            tempDirs.push(dirname(dbPath));
            runSql(dbPath, PRE_LEDGER_SQL);
            const counts = armProbes(dbPath, { openCodeServer: true });

            const db =
                opener === "synchronous" ? openDatabase(dbPath) : await openDatabaseAsync(dbPath);

            expect(db).toBeNull();
            expect(getMigrationOnOpenRefusal()).toEqual({
                persistedVersion: 0,
                supportedVersion: LATEST_SUPPORTED_VERSION,
                serverPids: [process.pid],
                blockingProcesses: [{ kind: "OpenCode server", pid: process.pid }],
            });
            expect(counts).toEqual({
                processList: opener === "synchronous" ? 3 : 0,
                identity: opener === "synchronous" ? 3 : 0,
                discovery: 3,
                asyncProcessList: opener === "synchronous" ? 0 : 1,
            });
            expect(readPersistedVersion(dbPath)).toBe(0);
        });
    }
});

describe("a store already at this build's version", () => {
    for (const opener of ["synchronous", "asynchronous"] as const) {
        it(`#given a confirmed Pi process #when the ${opener} opener opens it #then it makes no process probe`, async () => {
            const dbPath = useTempDataHome("storage-current-version-");
            copyCompleteStore(dbPath);
            const counts = armProbes(dbPath, { pi: true, openCodeServer: true });

            const db = opener === "synchronous" ? openDatabase() : await openDatabaseAsync();

            expect(db).not.toBeNull();
            expect(getMigrationOnOpenRefusal()).toBeNull();
            expect(counts).toEqual(NO_PROBES);
        });
    }
});
