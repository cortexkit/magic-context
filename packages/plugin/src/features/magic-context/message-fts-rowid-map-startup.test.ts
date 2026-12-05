import { expect, jest, spyOn, test } from "bun:test";
import { existsSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import * as workerPool from "../../shared/reusable-worker";
import { Database, withSqliteTransformPass } from "../../shared/sqlite";
import { observeSqliteBusy, startSqliteRetryClock } from "../../shared/sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "../../shared/sqlite-write-locker-test-support";
import { openTestDatabase } from "../../shared/test-db";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { startMessageFtsRowidMapBackfill } from "./message-fts-rowid-map";
import { startMessageTimeBackfill } from "./message-time-backfill";
import { runMigrations } from "./migrations";
import { closeDatabase, initializeDatabase, openDatabase, resolveDatabasePath } from "./storage-db";

test("opted-in managed startup fills legacy FTS rowid mappings", async () => {
    const home = createTestTempDirFromPath(join(tmpdir(), "mc-fts-startup-open-"));
    const previousHome = process.env.XDG_DATA_HOME;
    process.env.XDG_DATA_HOME = home;
    try {
        const seed = openDatabase(resolveDatabasePath().dbPath)!;
        seed.prepare(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content) VALUES('legacy',1,'m1','user','legacy text')",
        ).run();
        // Opening a fresh store completes its empty-index backfill. Re-arm
        // the cursor so the inserted legacy row represents unfinished maintenance.
        seed.exec("UPDATE message_fts_rowid_map_backfill_state SET completed=0 WHERE id=1");
        expect(seed.prepare("SELECT COUNT(*) AS n FROM message_fts_rowid_map").get()).toEqual({
            n: 0,
        });
        await closeDatabase();

        const db = await openTestDatabase();
        expect(
            db
                .prepare(
                    "SELECT COUNT(*) AS n FROM message_fts_rowid_map WHERE session_id='legacy'",
                )
                .get(),
        ).toEqual({ n: 1 });
        expect(
            db.prepare("SELECT completed FROM message_fts_rowid_map_backfill_state").get(),
        ).toEqual({ completed: 1 });
    } finally {
        await closeDatabase();
        if (previousHome === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = previousHome;
        rmSync(home, { recursive: true, force: true });
    }
}, 15000);

const busy = expect.objectContaining({ code: "SQLITE_BUSY" });

async function withStartupFixture(
    run: (fixture: {
        db: Database;
        path: string;
        mainTimeouts: number[];
        workerTimeouts: () => number[];
    }) => Promise<void>,
) {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-startup-backfill-"));
    const path = join(dir, "context.db");
    const startupProbe = observeSqliteBusy(
        (sql, method) => method === "exec" && sql === "BEGIN IMMEDIATE",
    );
    const db = new Database(path);
    const reuse = workerPool.reuseWorker;
    const worker = spyOn(workerPool, "reuseWorker").mockImplementation((entry, options, idleMs) =>
        reuse(
            options.workerData?.path === path && options.workerData?.ftsRowidBackfill
                ? new URL("./message-fts-rowid-map-startup-worker-test-support.ts", import.meta.url)
                : entry,
            options,
            idleMs,
        ),
    );
    try {
        initializeDatabase(db);
        runMigrations(db);
        db.exec("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000");
        db.prepare(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content) VALUES('legacy',1,'m1','user','private text')",
        ).run();
        db.exec(
            "DELETE FROM message_fts_rowid_map_backfill_state; DELETE FROM message_time_backfill_state",
        );
        startupProbe.timeouts.length = 0;
        const trace = `${path}.busy-attempts`;
        await run({
            db,
            path,
            mainTimeouts: startupProbe.timeouts,
            workerTimeouts: () =>
                existsSync(trace) ? readFileSync(trace, "utf8").trim().split("\n").map(Number) : [],
        });
    } finally {
        worker.mockRestore();
        await workerPool.resetReusableWorkersForTests();
        db.close();
        startupProbe.restore();
        rmSync(dir, { recursive: true, force: true });
    }
}

const mapState = (db: Database) =>
    db.prepare("SELECT completed FROM message_fts_rowid_map_backfill_state").get();
const timeState = (db: Database) =>
    db.prepare("SELECT completed FROM message_time_backfill_state").get();
const mapRows = (db: Database) =>
    db.prepare("SELECT COUNT(*) AS n FROM message_fts_rowid_map WHERE session_id='legacy'").get();

test("startup FTS map backfill uses a zero native timeout on the worker, not the serving handle", async () => {
    await withStartupFixture(async ({ db, path, mainTimeouts, workerTimeouts }) => {
        const locker = await startGatedSqliteWriteLocker(path);
        // Park the parent-side worker watchdogs; only the real worker reply
        // can settle the job while SQLite is held.
        jest.useFakeTimers();
        try {
            const backfill = startMessageFtsRowidMapBackfill(db);
            expect(mainTimeouts).toEqual([]);
            await expect(backfill).rejects.toThrow(busy);
            expect(mainTimeouts).toEqual([]);
            expect(workerTimeouts()).toEqual([0]);
            expect(mapState(db)).toBeNull();
            expect(mapRows(db)).toEqual({ n: 0 });
            locker.release();
            expect(await locker.exited).toBe(0);
            await startMessageFtsRowidMapBackfill(db);
            expect(workerTimeouts()).toEqual([0, 0]);
            expect(mapState(db)).toEqual({ completed: 1 });
            expect(mapRows(db)).toEqual({ n: 1 });
        } finally {
            jest.useRealTimers();
            locker.release();
            await locker.exited;
        }
    });
});

test("startup map and time jobs defer busy setup and resume outside their caller's foreground lane", async () => {
    await withStartupFixture(async ({ db, path, mainTimeouts, workerTimeouts }) => {
        const locker = await startGatedSqliteWriteLocker(path);
        const clock = startSqliteRetryClock();
        const reader = () => [];
        try {
            await withSqliteTransformPass(async () => {
                const map = startMessageFtsRowidMapBackfill(db);
                const time = startMessageTimeBackfill(db, reader);
                // Attach both rejection handlers before the other worker can reply.
                const mapResult = map.catch((error: unknown) => error);
                const timeResult = time.catch((error: unknown) => error);
                expect(mainTimeouts).toEqual([]);
                await clock.advance(0);
                expect(mainTimeouts).toEqual([25]);
                expect(await timeResult).toEqual(busy);
                expect(await mapResult).toEqual(busy);
                expect(workerTimeouts()).toEqual([0]);
            });
            expect(mapState(db)).toBeNull();
            expect(timeState(db)).toBeNull();
            locker.release();
            expect(await locker.exited).toBe(0);

            await startMessageFtsRowidMapBackfill(db);
            const time = startMessageTimeBackfill(db, reader);
            await clock.advance(0);
            expect(timeState(db)).toEqual({ completed: 1 });
            await time;
            expect(mainTimeouts).toEqual([25, 25]);
            expect(workerTimeouts()).toEqual([0, 0]);
            expect(mapRows(db)).toEqual({ n: 1 });
            expect(mapState(db)).toEqual({ completed: 1 });
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        } finally {
            clock.restore();
            locker.release();
            await locker.exited;
        }
    });
});
