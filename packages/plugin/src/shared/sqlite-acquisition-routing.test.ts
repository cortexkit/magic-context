import { expect, spyOn, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    Database,
    SqliteAcquisitionBusyError,
    withAsyncPrivilegedWriter,
    withPrivilegedWriter,
    withSqliteTransformPass,
} from "./sqlite";
import { observeSqliteBusy, startSqliteRetryClock } from "./sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "./sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "./test-temp-dir";

test("async writer never retries callback acquisition errors after work began", async () => {
    const db = new Database(":memory:");
    db.exec("CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER)");
    let calls = 0;
    try {
        await expect(
            withAsyncPrivilegedWriter(db, () => {
                calls++;
                throw new SqliteAcquisitionBusyError(new Error("nested BEGIN"));
            }),
        ).rejects.toThrow("acquisition remained busy");
        expect(calls).toBe(1);
    } finally {
        db.close();
    }
});

for (const mode of ["default", "immediate", "exclusive", "literal"] as const) {
    test(`shared SQLite retries ${mode} acquisition before running any writes`, async () => {
        const dir = createTestTempDirFromPath(join(tmpdir(), "mc-routed-acquisition-"));
        const path = join(dir, "context.db");
        const begins: string[] = [];
        let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
        let opened: Database | undefined;
        let holder: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
        let clockToRestore: ReturnType<typeof startSqliteRetryClock> | undefined;
        try {
            const probe = observeSqliteBusy(
                (sql, method) => method === "exec" && sql.startsWith("BEGIN "),
                (_, sql) => begins.push(sql),
            );
            probeToRestore = probe;
            const db = new Database(path);
            opened = db;
            db.exec(
                "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=50; CREATE TABLE result(value TEXT); CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER)",
            );
            const locker = await startGatedSqliteWriteLocker(path);
            holder = locker;
            const clock = startSqliteRetryClock();
            clockToRestore = clock;
            const abort = new AbortController();
            let calls = 0;
            const write = () => {
                calls++;
                db.prepare("INSERT INTO result VALUES (?)").run("once");
                return "managed";
            };
            await withSqliteTransformPass(async () => {
                const admission = withAsyncPrivilegedWriter(db, () => undefined, {
                    signal: abort.signal,
                });
                void admission.catch(() => {});
                try {
                    await clock.advance(0);
                    await clock.advance(499);
                    expect(probe.timeouts).toEqual([25]);
                    expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
                    locker.release();
                    expect(await locker.exited).toBe(0);
                    await clock.advance(1);
                    expect(probe.timeouts).toEqual([25, 25]);
                    await admission;
                } finally {
                    abort.abort();
                    await admission.catch(() => {});
                }
                if (mode === "literal") {
                    db.exec("BEGIN IMMEDIATE");
                    write();
                    db.exec("COMMIT");
                } else {
                    const transaction = db.transaction(write);
                    expect(mode === "default" ? transaction() : transaction[mode]()).toBe(
                        "managed",
                    );
                }
            });
            expect(calls).toBe(1);
            expect(probe.timeouts).toEqual([25, 25, 2000]);
            expect(begins).toEqual([
                "BEGIN IMMEDIATE",
                "BEGIN IMMEDIATE",
                mode === "exclusive" ? "BEGIN EXCLUSIVE" : "BEGIN IMMEDIATE",
            ]);
            expect(db.prepare("SELECT * FROM result").all()).toEqual([{ value: "once" }]);
        } finally {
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
}

test("routed transactions preserve nesting, receiver, arguments and rollback without callback retries", () => {
    const db = new Database(":memory:");
    db.exec(
        "CREATE TABLE result(value TEXT); CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER)",
    );
    let calls = 0;
    const transaction = db.transaction(function (this: { prefix: string }, value: string) {
        calls++;
        db.prepare("INSERT INTO result VALUES (?)").run(this.prefix + value);
        db.transaction(() => {
            db.exec("INSERT INTO result VALUES ('inner')");
        }).immediate();
        throw Object.assign(new Error("busy after writes"), { code: "SQLITE_BUSY" });
    });
    try {
        expect(() =>
            withSqliteTransformPass(() => transaction.call({ prefix: "outer-" }, "value")),
        ).toThrow("busy after writes");
        expect(calls).toBe(1);
        expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
    } finally {
        db.close();
    }
});

test("exhausted routed acquisition never enters the callback or multiplies privileged retries", async () => {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-routed-exhaustion-"));
    const path = join(dir, "context.db");
    const probe = observeSqliteBusy(
        (sql, method) => method === "exec" && sql === "BEGIN IMMEDIATE",
    );
    const db = new Database(path);
    db.exec(
        "PRAGMA journal_mode=WAL; CREATE TABLE result(value TEXT); CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER)",
    );
    db.exec("PRAGMA busy_timeout=0");
    const locker = await startGatedSqliteWriteLocker(path);
    let callbacks = 0;
    try {
        for (const run of [
            () => db.transaction(() => callbacks++)(),
            () => withPrivilegedWriter(db, () => callbacks++),
        ]) {
            expect(() => withSqliteTransformPass(run)).toThrow("acquisition remained busy");
            expect(callbacks).toBe(0);
        }
        expect(probe.timeouts).toEqual([2000, 2000]);
        expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
        locker.release();
        expect(await locker.exited).toBe(0);
        expect(withSqliteTransformPass(() => db.transaction(() => callbacks++)())).toBe(0);
        expect(callbacks).toBe(1);
    } finally {
        locker.release();
        await locker.exited;
        db.close();
        probe.restore();
        rmSync(dir, { recursive: true, force: true });
    }
});

for (const mode of ["run", "get", "all", "exec"] as const) {
    test(`foreground ${mode} autocommit waits share one turn budget and restore production timeout`, async () => {
        const dir = createTestTempDirFromPath(join(tmpdir(), "mc-autocommit-budget-"));
        const path = join(dir, "context.db");
        let now = 0;
        const charges = [1999, 1];
        const probe = observeSqliteBusy(
            (sql, method) =>
                (method === mode && sql.includes("'blocked'")) ||
                (method === "exec" && sql === "BEGIN IMMEDIATE"),
            (timeout) => {
                if (timeout > 0) now += charges.shift() ?? 0;
            },
        );
        const db = new Database(path);
        db.exec(
            "PRAGMA journal_mode=WAL; CREATE TABLE result(value TEXT); PRAGMA busy_timeout=5000",
        );
        const locker = await startGatedSqliteWriteLocker(path);
        const clock = spyOn(performance, "now").mockImplementation(() => now);
        try {
            withSqliteTransformPass(() => {
                for (let attempt = 0; attempt < 3; attempt++) {
                    // Nested foreground wrappers must reuse the turn's remaining budget.
                    expect(() =>
                        withSqliteTransformPass(() => {
                            if (mode === "exec") db.exec("INSERT INTO result VALUES ('blocked')");
                            else
                                db.prepare("INSERT INTO result VALUES ('blocked') RETURNING value")[
                                    mode
                                ]();
                        }),
                    ).toThrow("acquisition remained busy");
                }
                expect(() => db.exec("BEGIN IMMEDIATE")).toThrow("acquisition remained busy");
            });
            // At 1999ms one millisecond remains; at 2000ms neither SQL nor BEGIN may wait.
            expect(probe.timeouts).toEqual(
                mode === "exec" ? [2000, 1, 0, 0] : [0, 2000, 0, 1, 0, 0, 0],
            );
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
            expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
            locker.release();
            expect(await locker.exited).toBe(0);
            withSqliteTransformPass(() => db.prepare("INSERT INTO result VALUES ('free')").run());
            expect(db.prepare("SELECT * FROM result").all()).toEqual([{ value: "free" }]);
        } finally {
            clock.mockRestore();
            locker.release();
            await locker.exited;
            db.close();
            probe.restore();
            rmSync(dir, { recursive: true, force: true });
        }
    });
}
