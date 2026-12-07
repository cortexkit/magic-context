import { describe, expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    Database,
    isTransientSqliteError,
    withAsyncPrivilegedWriter,
    withPrivilegedWriter,
} from "./sqlite";
import { observeSqliteBusy, startSqliteRetryClock } from "./sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "./sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "./test-temp-dir";

describe("writer acquisition", () => {
    test("exhausted async admission preserves the foreground budget and never invokes the callback", async () => {
        const dir = createTestTempDirFromPath(join(tmpdir(), "mc-writer-budget-"));
        const path = join(dir, "context.db");
        const abort = new AbortController();
        let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
        let opened: Database | undefined;
        let holder: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
        let clockToRestore: ReturnType<typeof startSqliteRetryClock> | undefined;
        let admission: Promise<void> | undefined;
        try {
            const probe = observeSqliteBusy(
                (sql, method) => method === "exec" && sql === "BEGIN IMMEDIATE",
            );
            probeToRestore = probe;
            const db = new Database(path);
            opened = db;
            db.exec(`PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
                CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER);
                CREATE TABLE result(value TEXT)`);
            const locker = await startGatedSqliteWriteLocker(path);
            holder = locker;
            const clock = startSqliteRetryClock();
            clockToRestore = clock;
            let calls = 0;
            let settled = false;
            const write = () => {
                calls++;
                db.exec("INSERT INTO result VALUES ('once')");
            };
            const pending = withAsyncPrivilegedWriter(db, write, { signal: abort.signal }).finally(
                () => {
                    settled = true;
                },
            );
            admission = pending;
            void pending.catch(() => {});
            await clock.advance(0);
            await clock.advance(500);
            for (let retry = 0; retry < 15; retry++) await clock.advance(1000);
            await clock.advance(999);
            expect(settled).toBe(false);
            expect(probe.timeouts).toEqual(Array(17).fill(25));
            await clock.advance(1);
            expect(probe.timeouts).toEqual([...Array(17).fill(25), 0]);
            await clock.advance(0);
            expect(settled).toBe(true);
            await expect(pending).rejects.toThrow("acquisition remained busy");
            expect(calls).toBe(0);
            expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
            locker.release();
            expect(await locker.exited).toBe(0);
            await withAsyncPrivilegedWriter(db, write);
            expect(calls).toBe(1);
            expect(db.prepare("SELECT * FROM result").all()).toEqual([{ value: "once" }]);
        } finally {
            abort.abort();
            await admission?.catch(() => {});
            clockToRestore?.restore();
            try {
                holder?.release();
                await holder?.exited;
                opened?.close();
            } finally {
                probeToRestore?.restore();
                rmSync(dir, { recursive: true, force: true });
            }
        }
    });

    test("busy callback rolls back without retrying mutations", () => {
        const db = new Database(":memory:");
        db.exec(
            "CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER); CREATE TABLE result(value TEXT)",
        );
        let calls = 0;
        try {
            expect(() =>
                withPrivilegedWriter(db, () => {
                    calls++;
                    db.exec("INSERT INTO result VALUES ('partial')");
                    throw Object.assign(new Error("after acquisition"), { code: "SQLITE_BUSY" });
                }),
            ).toThrow("after acquisition");
            expect(calls).toBe(1);
            expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
        } finally {
            db.close();
        }
    });

    test("recognizes Bun extended and Node numeric contention codes only", () => {
        expect(isTransientSqliteError({ code: "SQLITE_BUSY_SNAPSHOT" })).toBe(true);
        expect(isTransientSqliteError({ code: "ERR_SQLITE_ERROR", errcode: 5 })).toBe(true);
        expect(isTransientSqliteError({ code: "ERR_SQLITE_ERROR", errcode: 262 })).toBe(true);
        expect(isTransientSqliteError({ code: "SQLITE_CORRUPT" })).toBe(false);
    });
});
