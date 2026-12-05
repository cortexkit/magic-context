/// <reference types="bun-types" />

// A store that no build has ever upgraded (persisted upstream version 0) has
// nothing for the live-process migration guard to protect, so its first open
// must not look at other processes at all: not the Pi process list, not the
// OpenCode discovery records. These tests count every probe through the
// guard's own injection points, so a probe that runs and happens to find
// nothing still fails them.

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import type { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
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
import {
    __resetRpcDiscoveryFsForTests,
    __resetSchemaFenceStateForTests,
    __setRpcDiscoveryFsForTests,
    closeDatabase,
    getMigrationOnOpenRefusal,
    getPersistedSchemaVersion,
    getUnconfirmedMigrationHolders,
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
                started_at: 1_200_000,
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
        return blockers.pi ? PI_PROCESS_LIST_WITH_START : "";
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

describe("a new store (upstream version 0) is created without the live-process migration guard", () => {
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

    it("#when the guard is skipped for a new store #then one log line names the store and the version it is created at", () => {
        const dbPath = useTempDataHome("storage-new-store-log-");
        armProbes(dbPath, { pi: true });
        const log = spyOn(logger, "log");
        try {
            expect(openDatabase()).not.toBeNull();
            const lines = log.mock.calls
                .map((call) => String(call[0]))
                .filter((line) => line.includes("new store"));
            expect(lines).toEqual([
                `[magic-context] storage: ${dbPath} is a new store; creating it at upstream migration v${LATEST_SUPPORTED_VERSION} without the live-process migration guard`,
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
