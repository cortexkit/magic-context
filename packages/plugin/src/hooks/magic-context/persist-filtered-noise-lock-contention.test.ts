/// <reference types="bun-types" />

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    appendCompartments,
    getCompartments,
} from "../../features/magic-context/compartment-storage";
import { runMigrations } from "../../features/magic-context/migrations";
import {
    BOOT_SQLITE_BUSY_TIMEOUT_MS,
    initializeDatabase,
    openDatabase,
} from "../../features/magic-context/storage-db";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { startGatedSqliteWriteLocker } from "../../shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { persistFilteredNoise } from "./persist-filtered-noise";
import { readSessionChunk, setRawMessageProvider } from "./read-session-chunk";

const cleanups: Array<() => void> = [];

afterEach(() => {
    for (const cleanup of cleanups.splice(0).reverse()) cleanup();
});

const REAL_COMPARTMENT = {
    sequence: 0,
    startMessage: 1,
    endMessage: 1,
    startMessageId: "m1",
    endMessageId: "m1",
    title: "Real",
    content: "Full",
    p1: "Full",
    p2: "Short",
    p3: "Tiny",
    p4: "Title",
};

/** Seed one real compartment and a raw provider whose ordinal 2 is filtered noise. */
function seedSession(db: Database, sessionId: string): void {
    appendCompartments(db, sessionId, [REAL_COMPARTMENT]);
    cleanups.push(
        setRawMessageProvider(sessionId, {
            readMessages: () => [
                {
                    ordinal: 2,
                    id: "m2",
                    role: "assistant",
                    parts: [{ type: "reasoning", text: "noise" }],
                },
            ],
        }),
    );
}

function persistNoiseHead(db: Database, sessionId: string): boolean {
    return persistFilteredNoise(db, sessionId, readSessionChunk(sessionId, 1000, 2, 3), 3);
}

function fileBackedSession(sessionId: string) {
    const directory = createTestTempDirFromPath(
        join(tmpdir(), "persist-filtered-noise-lock-contention-"),
    );
    cleanups.push(() => rmSync(directory, { recursive: true, force: true }));
    const dbPath = join(directory, "context.db");
    const db = openDatabase(dbPath);
    if (!db) throw new Error("file-backed test database did not open");
    cleanups.push(() => closeQuietly(db));
    seedSession(db, sessionId);
    return { db, dbPath };
}

describe("persistFilteredNoise write lock", () => {
    it("inherits the outside-pass timeout and appends only after the holder commits", async () => {
        const sessionId = "ses_noise_gated_lock";
        const { db, dbPath } = fileBackedSession(sessionId);
        const locker = await startGatedSqliteWriteLocker(dbPath);
        const nativeExec = db.exec.bind(db);
        const timeoutsAtBegin: number[] = [];
        const exec = spyOn(db, "exec").mockImplementation((sql) => {
            if (sql !== "BEGIN IMMEDIATE") return nativeExec(sql);
            const { timeout } = db.prepare("PRAGMA busy_timeout").get() as { timeout: number };
            timeoutsAtBegin.push(timeout);
            // Observe the timeout the write inherited, then get a real BUSY result
            // without spending that timeout on a holder that cannot release yet.
            nativeExec("PRAGMA busy_timeout=0");
            try {
                return nativeExec(sql);
            } finally {
                nativeExec(`PRAGMA busy_timeout=${timeout}`);
            }
        });
        try {
            expect(() => persistNoiseHead(db, sessionId)).toThrow(
                expect.objectContaining({ code: "SQLITE_BUSY" }),
            );
            expect(timeoutsAtBegin).toEqual([BOOT_SQLITE_BUSY_TIMEOUT_MS]);
            expect(getCompartments(db, sessionId).map((row) => row.endMessageId)).toEqual(["m1"]);
        } finally {
            exec.mockRestore();
            locker.release();
            expect(await locker.exited).toBe(0);
        }
        expect(persistNoiseHead(db, sessionId)).toBe(true);
        expect(getCompartments(db, sessionId).map((row) => row.endMessageId)).toEqual(["m1", "m2"]);
    }, 20_000);

    it("waits outside a pass for a brief write lock without a partial append", async () => {
        const sessionId = "ses_noise_lock";
        const { db, dbPath } = fileBackedSession(sessionId);
        const locker = await startGatedSqliteWriteLocker(dbPath, 200);
        try {
            // Bun cannot observe the wait inside SQLite's busy handler. If the caller
            // stalls, the holder may commit before it reaches SQLite. The gated test
            // above proves contention; this call catches fail-fast writer admission
            // when the process reaches SQLite while the holder is still active.
            locker.release();
            expect(persistNoiseHead(db, sessionId)).toBe(true);
            expect(getCompartments(db, sessionId).map((row) => row.endMessageId)).toEqual([
                "m1",
                "m2",
            ]);
        } finally {
            expect(await locker.exited).toBe(0);
        }
    }, 20_000);

    describe("called inside a caller's transaction", () => {
        function memoryDb(): Database {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            cleanups.push(() => db.close());
            return db;
        }

        it("nests as a savepoint inside an immediate transaction and rolls back with it", () => {
            const db = memoryDb();
            const sessionId = "ses_nested_immediate";
            seedSession(db, sessionId);

            expect(() =>
                db
                    .transaction(() => {
                        expect(persistNoiseHead(db, sessionId)).toBe(true);
                        expect(getCompartments(db, sessionId)).toHaveLength(2);
                        throw new Error("outer rollback");
                    })
                    .immediate(),
            ).toThrow("outer rollback");
            expect(getCompartments(db, sessionId)).toHaveLength(1);
        });

        it("nests inside a deferred transaction and a manual BEGIN IMMEDIATE", () => {
            const db = memoryDb();
            const sessionId = "ses_nested_other";
            seedSession(db, sessionId);

            db.transaction(() => {
                expect(persistNoiseHead(db, sessionId)).toBe(true);
            })();
            expect(getCompartments(db, sessionId)).toHaveLength(2);

            db.exec("DELETE FROM compartments WHERE sequence = 1");
            db.exec("BEGIN IMMEDIATE");
            try {
                expect(persistNoiseHead(db, sessionId)).toBe(true);
                db.exec("COMMIT");
            } catch (error) {
                db.exec("ROLLBACK");
                throw error;
            }
            expect(getCompartments(db, sessionId)).toHaveLength(2);
        });
    });
});
