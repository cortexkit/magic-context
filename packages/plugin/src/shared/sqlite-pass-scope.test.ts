import { expect, spyOn, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { log } from "./logger";
import {
    beginSqliteWriterAsync,
    Database,
    guardSqliteTransformPass,
    indexCoordinationInput,
    registerSqliteDiagnosticSink,
    SqliteAcquisitionBusyError,
    withAsyncPrivilegedWriter,
    withIndexChunk,
    withPrivilegedWriter,
    withSqliteBackgroundWriter,
    withSqliteTransformPass,
} from "./sqlite";
import { observeSqliteBusy, startSqliteRetryClock } from "./sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "./sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "./test-temp-dir";

function fixture() {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-busy-yield-"));
    const path = join(dir, "context.db");
    const db = new Database(path);
    db.exec(`PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;
        CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER);
        CREATE TABLE result(value TEXT)`);
    return {
        db,
        path,
        close: () => {
            db.close();
            rmSync(dir, { recursive: true, force: true });
        },
    };
}

async function withHeldWriter(
    run: (fixture: {
        db: Database;
        timeouts: number[];
        release: () => Promise<void>;
        write: () => void;
        rows: () => unknown;
    }) => Promise<void>,
) {
    let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
    let opened: ReturnType<typeof fixture> | undefined;
    let holder: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
    try {
        const probe = observeSqliteBusy(
            (sql, method) => method === "exec" && sql === "BEGIN IMMEDIATE",
        );
        probeToRestore = probe;
        opened = fixture();
        const { db, path } = opened;
        const locker = await startGatedSqliteWriteLocker(path);
        holder = locker;
        const release = async () => {
            locker.release();
            expect(await locker.exited).toBe(0);
        };
        await run({
            db,
            timeouts: probe.timeouts,
            release,
            write: () => void db.exec("INSERT INTO result VALUES ('once')"),
            rows: () => db.prepare("SELECT * FROM result").all(),
        });
    } finally {
        try {
            holder?.release();
            await holder?.exited;
            opened?.close();
        } finally {
            probeToRestore?.restore();
        }
    }
}

test("tool-style transaction outside a pass inherits the production wait", async () => {
    await withHeldWriter(async ({ db, timeouts, release, write, rows }) => {
        const transaction = db.transaction(write).immediate;
        expect(transaction).toThrow(expect.objectContaining({ code: "SQLITE_BUSY" }));
        expect(timeouts).toEqual([5000]);
        expect(rows()).toEqual([]);
        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        await release();
        transaction();
        expect(rows()).toEqual([{ value: "once" }]);
    });
});

test("named background acquisition uses a short wait and leaves work for retry", async () => {
    await withHeldWriter(async ({ db, timeouts, release, write, rows }) => {
        const attempt = () => withSqliteBackgroundWriter(() => db.transaction(write)());
        expect(attempt).toThrow(expect.objectContaining({ code: "SQLITE_BUSY" }));
        expect(timeouts).toEqual([25]);
        expect(rows()).toEqual([]);
        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        await release();
        attempt();
        expect(rows()).toEqual([{ value: "once" }]);
    });
});

test("foreground admission keeps the loop ticking while a separate writer holds the lock", async () => {
    await withHeldWriter(async ({ db, timeouts, release, write, rows }) => {
        const clock = startSqliteRetryClock();
        const abort = new AbortController();
        const heartbeat = new Promise<void>((resolve) => setImmediate(resolve));
        const pending = withSqliteTransformPass(() =>
            withAsyncPrivilegedWriter(db, write, { signal: abort.signal }),
        );
        void pending.catch(() => {});
        try {
            await heartbeat;
            expect(timeouts).toEqual([25]);
            expect(rows()).toEqual([]);
            await release();
            await clock.advance(500);
            expect(timeouts).toEqual([25, 25]);
            await pending;
            expect(rows()).toEqual([{ value: "once" }]);
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        } finally {
            abort.abort();
            await pending.catch(() => {});
            clock.restore();
        }
    });
});

function holdMaintenancePermit() {
    const gate = Promise.withResolvers<void>();
    const held = withIndexChunk(indexCoordinationInput(), () => gate.promise);
    return async () => {
        gate.resolve();
        await held;
    };
}

for (const scenario of ["permit free", "permit held", "budget exhausted"] as const) {
    test(`writer admission retries a busy BEGIN (${scenario})`, async () => {
        await withHeldWriter(async ({ db, timeouts, release, write, rows }) => {
            const releasePermit = scenario === "permit free" ? undefined : holdMaintenancePermit();
            const exhausted = scenario === "budget exhausted";
            const backoff = Promise.withResolvers<"backoff">();
            const clock = startSqliteRetryClock((delay) => {
                if (delay === 500) backoff.resolve("backoff");
            });
            const abort = new AbortController();
            const diagnostics: string[] = [];
            const retries: SqliteAcquisitionBusyError[] = [];
            registerSqliteDiagnosticSink((line) => diagnostics.push(line));
            const operation = () => {
                write();
                return "managed";
            };
            const pending = withAsyncPrivilegedWriter(
                db,
                releasePermit ? async () => operation() : operation,
                {
                    signal: abort.signal,
                    budgetMs: exhausted ? 501 : 1000,
                    beforeRetry: (error) => {
                        retries.push(error);
                    },
                },
            );
            const outcome = pending.then(
                (value) => ({ value }),
                (error: unknown) => ({ error }),
            );
            try {
                expect(timeouts).toEqual(releasePermit ? [] : [25]);
                if (releasePermit) {
                    await releasePermit();
                    await clock.advance(1);
                }
                // Race the scheduled backoff against premature rejection so a lost
                // retry fails here instead of leaving the test waiting on a timer.
                const next = await Promise.race([backoff.promise, outcome]);
                expect({ next, begins: timeouts.length, retries: retries.length }).toEqual({
                    next: "backoff",
                    begins: 1,
                    retries: 1,
                });
                expect(rows()).toEqual([]);
                if (!exhausted) await release();
                await clock.advance(500);
                if (exhausted) {
                    await expect(pending).rejects.toBeInstanceOf(SqliteAcquisitionBusyError);
                    expect(timeouts).toEqual([25, 0]);
                    expect(retries).toHaveLength(2);
                    expect(rows()).toEqual([]);
                    expect(diagnostics.filter((line) => line.includes("outcome=busy"))).toEqual([
                        expect.stringContaining("acquire_ms=501 attempts=2 outcome=busy"),
                    ]);
                } else {
                    expect(await pending).toBe("managed");
                    expect(timeouts).toEqual([25, 25]);
                    expect(retries).toHaveLength(1);
                    expect(rows()).toEqual([{ value: "once" }]);
                }
            } finally {
                abort.abort();
                await releasePermit?.();
                await clock.advance(1);
                await outcome;
                clock.restore();
                registerSqliteDiagnosticSink(log);
            }
        });
    });
}

test("writer admission does not retry a callback throw after waiting for the permit", async () => {
    const { db, close } = fixture();
    const releasePermit = holdMaintenancePermit();
    const clock = startSqliteRetryClock();
    const busy = new SqliteAcquisitionBusyError(new Error("nested BEGIN"));
    let callbacks = 0;
    let retries = 0;
    const pending = withAsyncPrivilegedWriter(
        db,
        () => {
            callbacks++;
            db.exec("INSERT INTO result VALUES ('rolled back')");
            throw busy;
        },
        {
            budgetMs: 1,
            beforeRetry: () => {
                retries++;
            },
        },
    );
    void pending.catch(() => {});
    try {
        expect(callbacks).toBe(0);
        await releasePermit();
        await clock.advance(1);
        await expect(pending).rejects.toBe(busy);
        expect({ callbacks, retries }).toEqual({ callbacks: 1, retries: 0 });
        expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
    } finally {
        await releasePermit();
        await clock.advance(1);
        await pending.catch(() => {});
        clock.restore();
        close();
    }
});

test("a foreground in-pass writer has bounded 2000ms tolerance and restores its timeout", async () => {
    await withHeldWriter(async ({ db, timeouts, release, write, rows }) => {
        const attempt = () => withSqliteTransformPass(() => withPrivilegedWriter(db, write));
        expect(attempt).toThrow(SqliteAcquisitionBusyError);
        expect(timeouts).toEqual([2000]);
        expect(rows()).toEqual([]);
        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        await release();
        attempt();
        expect(rows()).toEqual([{ value: "once" }]);
    });
});

test("foreground deferred read snapshots do not change the writer timeout", () => {
    const { db, close } = fixture();
    const exec = spyOn(db, "exec");
    try {
        withSqliteTransformPass(() => {
            const read = () =>
                db.prepare("SELECT COUNT(*) AS count FROM context_privilege_state").get();
            expect(db.transaction(read).deferred()).toEqual({ count: 0 });
            db.exec("BEGIN");
            expect(read()).toEqual({ count: 0 });
            db.exec("COMMIT");
        });
        expect(exec.mock.calls.filter(([sql]) => /^PRAGMA busy_timeout=/i.test(sql))).toEqual([]);
        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
    } finally {
        exec.mockRestore();
        close();
    }
});

test("ready background publication retries on a timer and retains its write", async () => {
    await withHeldWriter(async ({ db, timeouts, release, write, rows }) => {
        const clock = startSqliteRetryClock();
        const begin = () => beginSqliteWriterAsync(db, "historian-publish");
        let refusal: unknown;
        void begin().catch((error: unknown) => {
            refusal = error;
        });
        try {
            await clock.advance(499);
            expect(timeouts).toEqual([25]);
            await clock.advance(1);
            expect(timeouts).toEqual([25, 25]);
            for (let retry = 0; retry < 15; retry++) await clock.advance(1000);
            await clock.advance(999);
            expect(refusal).toBeUndefined();
            expect(timeouts).toEqual(Array(17).fill(25));
            await clock.advance(1);
            expect(refusal).toMatchObject({ code: "SQLITE_BUSY" });
            expect(timeouts).toEqual(Array(18).fill(25));
            expect(db.inTransaction).toBe(false);
            expect(rows()).toEqual([]);
            const pending = begin();
            void pending.catch(() => {});
            await release();
            await clock.advance(499);
            expect(db.inTransaction).toBe(false);
            await clock.advance(1);
            expect(timeouts).toEqual(Array(20).fill(25));
            await pending;
            write();
            db.exec("COMMIT");
            expect(rows()).toEqual([{ value: "once" }]);
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        } finally {
            clock.restore();
        }
    });
});

test("an in-pass BEGIN allows 250ms for an independently held writer", async () => {
    await withHeldWriter(async ({ db, timeouts, release, write, rows }) => {
        const attempt = () =>
            withSqliteTransformPass(() => {
                guardSqliteTransformPass({ assert() {}, remainingMs: () => 250 });
                withPrivilegedWriter(db, write);
            });
        expect(attempt).toThrow(SqliteAcquisitionBusyError);
        expect(timeouts).toEqual([250]);
        expect(rows()).toEqual([]);
        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        await release();
        attempt();
        expect(rows()).toEqual([{ value: "once" }]);
    });
});
