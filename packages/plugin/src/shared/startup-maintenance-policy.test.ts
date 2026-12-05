import { afterEach, expect, jest, spyOn, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import ts from "typescript";
import * as messageTime from "../features/magic-context/message-time-backfill";
import {
    __getDatabaseStartupStateForTests,
    __setScheduleStartupMaintenanceOnOpenForTests,
    __waitForDatabaseStartupForTests,
    closeDatabase,
    getPersistedSchemaVersion,
    LATEST_SUPPORTED_VERSION,
    openDatabase,
    openDatabaseAsync,
} from "../features/magic-context/storage-db";
import * as toolOwner from "../features/magic-context/tool-owner-backfill";
import * as warmup from "../hooks/magic-context/raw-ordinal-warmup";
import { _resetHarnessForTesting, setHarness } from "./harness";
import { resetReusableWorkersForTests } from "./reusable-worker";
import * as pluginImports from "./stale-plugin-build";
import { createTestTempDir } from "./test-temp-dir";

const root = resolve(import.meta.dir, "../../../..");
const originalDataHome = process.env.XDG_DATA_HOME;

afterEach(async () => {
    await closeDatabase();
    if (originalDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalDataHome;
});

function preloads(packageName: string): string[] {
    return Bun.TOML.parse(readFileSync(join(root, "packages", packageName, "bunfig.toml"), "utf8"))
        .test.preload as string[];
}

test.each([
    "plugin",
    "pi-plugin",
])("%s unit preload preserves isolation and disables startup maintenance", (packageName) => {
    expect(preloads(packageName)).toEqual(["./src/test-preload.ts"]);
    const path = join(root, "packages", packageName, "src/test-preload.ts");
    const source = ts.createSourceFile(
        path,
        readFileSync(path, "utf8"),
        ts.ScriptTarget.Latest,
        true,
    );
    const statements = source.statements.map((statement) => statement.getText(source));
    // Inspect statements, not comments: a commented-out policy must fail this guard.
    expect(statements[0]).toBe("delete process.env.OPENCODE_DB;");
    expect(statements[1]).toBe(
        'await import(new URL("../test-preload.ts", import.meta.url).href);',
    );
    expect(statements.at(-1)).toBe("__setScheduleStartupMaintenanceOnOpenForTests(false);");
    const storageModule =
        packageName === "plugin"
            ? "./features/magic-context/storage-db"
            : "@magic-context/core/features/magic-context/storage-db";
    expect(statements[2]).toMatch(
        new RegExp(
            `const \\{ __setScheduleStartupMaintenanceOnOpenForTests \\} = await import\\(\\s*"${storageModule}"\\s*\\);`,
        ),
    );
});

test("Pi startup maps FTS rows without importing or backfilling the OpenCode store", async () => {
    const home = createTestTempDir("mc-pi-startup-policy-");
    process.env.XDG_DATA_HOME = home.dir;
    _resetHarnessForTesting();
    setHarness("pi");
    const previous = __setScheduleStartupMaintenanceOnOpenForTests(true);
    // Keep an erroneous OpenCode branch observable without opening a host store.
    const toolOwners = spyOn(toolOwner, "runToolOwnerBackfill").mockImplementation(() => {
        throw new Error("This fixture has no OpenCode tool-owner source");
    });
    const messageTimes = spyOn(messageTime, "startMessageTimeBackfill").mockResolvedValue();
    try {
        const db = openDatabase();
        if (!db) throw new Error("Throwaway Pi context store unavailable");
        expect(__getDatabaseStartupStateForTests(db).timerScheduled).toBe(true);
        db.exec(`
            INSERT INTO message_history_fts(session_id, message_ordinal, message_id, role, content)
            VALUES ('legacy-pi', 1, 'pi-message', 'user', 'indexed in Pi');
            DELETE FROM message_fts_rowid_map_backfill_state;
            UPDATE message_time_backfill_state
            SET cursor_session_id = 'opencode-progress', cursor_ordinal = 42, updated_at = 1234
            WHERE id = 1;
        `);
        const cursor = db.prepare("SELECT * FROM message_time_backfill_state WHERE id = 1");
        const expected = {
            id: 1,
            cursor_session_id: "opencode-progress",
            cursor_ordinal: 42,
            completed: 0,
            updated_at: 1234,
        };
        expect(cursor.get()).toEqual(expected);

        // The FTS worker only uses context.db. Park its watchdogs while waiting
        // for its real reply, and count lazy imports from the joined startup chain.
        jest.useFakeTimers({ doNotFake: ["setImmediate", "nextTick", "queueMicrotask"] });
        const imports = spyOn(pluginImports, "importPluginModule");
        try {
            await __waitForDatabaseStartupForTests(db);
            expect({
                toolOwners: toolOwners.mock.calls.length,
                readerImports: imports.mock.calls.length,
                messageTimes: messageTimes.mock.calls.length,
            }).toEqual({ toolOwners: 0, readerImports: 0, messageTimes: 0 });
            expect(cursor.get()).toEqual(expected);
            expect(
                db
                    .prepare(
                        "SELECT message_ordinal FROM message_fts_rowid_map WHERE session_id = ?",
                    )
                    .get("legacy-pi"),
            ).toEqual({ message_ordinal: 1 });
        } finally {
            imports.mockRestore();
            jest.useRealTimers();
        }
    } finally {
        await closeDatabase();
        await resetReusableWorkersForTests();
        toolOwners.mockRestore();
        messageTimes.mockRestore();
        __setScheduleStartupMaintenanceOnOpenForTests(previous);
        _resetHarnessForTesting();
        home.cleanup();
    }
});

test("CLI uses the unit policy while end-to-end preloads only isolate test files and stores", () => {
    expect(preloads("cli")).toEqual(["../plugin/src/test-preload.ts"]);
    expect(preloads("e2e-tests")).toEqual(["./src/test-preload.ts", "../plugin/test-preload.ts"]);
    for (const path of [
        "packages/plugin/test-preload.ts",
        "packages/e2e-tests/src/test-preload.ts",
    ]) {
        const isolation = readFileSync(join(root, path), "utf8");
        expect(isolation).not.toContain("delete process.env.OPENCODE_DB");
        expect(isolation).not.toContain("__setScheduleStartupMaintenanceOnOpenForTests");
        expect(isolation).not.toContain("src/test-preload");
    }
});

test.each([
    "sync",
    "async",
] as const)("default unit %s open schedules no startup job, but an opted-in open does", async (mode) => {
    process.env.XDG_DATA_HOME = createTestTempDir("mc-startup-policy-").dir;
    const worker = spyOn(warmup, "runSessionWarmupWorker").mockResolvedValue({
        ftsRowidBackfill: true,
    });
    const time = spyOn(messageTime, "startMessageTimeBackfill").mockResolvedValue();
    const open = () => (mode === "sync" ? openDatabase() : openDatabaseAsync());
    try {
        const db = (await open())!;
        expect(db).not.toBeNull();
        expect(getPersistedSchemaVersion(db)).toBe(LATEST_SUPPORTED_VERSION);
        expect(__getDatabaseStartupStateForTests(db)).toEqual({
            timerScheduled: false,
            running: null,
        });
        await __waitForDatabaseStartupForTests(db);
        expect(worker).not.toHaveBeenCalled();
        expect(time).not.toHaveBeenCalled();
        await closeDatabase();

        const previous = __setScheduleStartupMaintenanceOnOpenForTests(true);
        try {
            const optedIn = (await open())!;
            expect(__getDatabaseStartupStateForTests(optedIn)).toEqual({
                timerScheduled: true,
                running: null,
            });
            await __waitForDatabaseStartupForTests(optedIn);
            expect(__getDatabaseStartupStateForTests(optedIn)).toEqual({
                timerScheduled: false,
                running: expect.any(Promise),
            });
            expect(worker).toHaveBeenCalledTimes(1);
            expect(time).toHaveBeenCalledTimes(1);
        } finally {
            __setScheduleStartupMaintenanceOnOpenForTests(previous);
        }
    } finally {
        await closeDatabase();
        worker.mockRestore();
        time.mockRestore();
    }
});
