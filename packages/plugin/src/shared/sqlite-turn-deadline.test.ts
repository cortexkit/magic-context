import { Database as NativeDatabase } from "bun:sqlite";
import { expect, spyOn, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    createSqliteTurnDatabase,
    Database,
    withoutSqliteTransformPass,
    withSqliteTurnDeadline,
} from "./sqlite";
import { observeSqliteBusy } from "./sqlite-busy-test-support";
import { startGatedSqliteLocker } from "./sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "./test-temp-dir";

const readSql = "SELECT * FROM t";
const busy = expect.objectContaining({ code: "SQLITE_BUSY" });

async function fixture(
    matches: Parameters<typeof observeSqliteBusy>[0],
    run: (db: Database, path: string, timeouts: number[]) => Promise<void>,
) {
    const root = createTestTempDirFromPath(join(tmpdir(), "sqlite-turn-deadline-"));
    const path = join(root, "context.db");
    let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
    let opened: ReturnType<typeof createSqliteTurnDatabase> | undefined;
    try {
        const probe = observeSqliteBusy(matches);
        probeToRestore = probe;
        const db = createSqliteTurnDatabase(path);
        opened = db;
        db.exec(
            "PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=900; CREATE TABLE t(value); INSERT INTO t VALUES(1)",
        );
        await run(db, path, probe.timeouts);
    } finally {
        opened?.close();
        probeToRestore?.restore();
        rmSync(root, { recursive: true, force: true });
    }
}

async function hold(path: string, reader = false) {
    const locker = await startGatedSqliteLocker(path, reader ? { read: readSql } : "exclusive");
    return async () => {
        locker.release();
        expect(await locker.exited).toBe(0);
    };
}

function bounded(operation: () => unknown, timeouts: number[]) {
    expect(() => withSqliteTurnDeadline(() => 80, operation)).toThrow(busy);
    expect(timeouts).toEqual([80]);
}

test("ordinary connections keep native cached SELECT methods", () => {
    const db = new Database(":memory:");
    const native = new NativeDatabase(":memory:");
    try {
        expect(db.prepare("SELECT 1").get).toBe(native.prepare("SELECT 1").get);
    } finally {
        db.close();
        native.close();
    }
});

test("native deadlines read the connection timeout once, not per cached execution", () => {
    let reads = 0;
    const prepare = Database.prototype.prepare;
    const spy = spyOn(Database.prototype, "prepare").mockImplementation(function (
        this: Database,
        sql: string,
    ) {
        const statement = prepare.call(this, sql);
        if (sql === "PRAGMA busy_timeout") {
            const get = statement.get.bind(statement);
            statement.get = (...args: unknown[]) => {
                reads++;
                return get(...args);
            };
        }
        return statement;
    });
    let db: Database | undefined;
    try {
        db = createSqliteTurnDatabase(":memory:");
        db.exec("PRAGMA busy_timeout=900");
        const query = db.prepare("SELECT 1 AS value");
        withSqliteTurnDeadline(
            () => 80,
            () => {
                for (let i = 0; i < 100; i++) expect(query.get()).toEqual({ value: 1 });
            },
        );
        expect(reads).toBe(1);
        withSqliteTurnDeadline(
            () => 80,
            () => {
                expect(db!.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 900 });
            },
        );
    } finally {
        db?.close();
        spy.mockRestore();
    }
});

test("timeout cache follows scripts, prepared setters, comments and failed prefixes", async () => {
    await fixture(
        (sql, method) => sql === readSql && method === "get",
        async (db, path, timeouts) => {
            db.exec(
                "PRAGMA main.busy_timeout(900); SELECT '; PRAGMA busy_timeout=0;'; -- PRAGMA busy_timeout=1",
            );
            db.prepare("PRAGMA busy_timeout=800").get();
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 800 });
            expect(() => db.exec("PRAGMA busy_timeout=700; SELECT * FROM missing_table")).toThrow();
            const read = db.prepare(readSql);
            const release = await hold(path);
            try {
                bounded(() => read.get(), timeouts);
                expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 700 });
            } finally {
                await release();
            }
            expect(read.get()).toEqual({ value: 1 });
        },
    );
});

test("timeout cache follows prepare-time PRAGMA effects", () => {
    const db = createSqliteTurnDatabase(":memory:");
    const physicalTimeout = () =>
        (db.prepare("PRAGMA busy_timeout").get() as { timeout: number }).timeout;
    const harmlessRead = () =>
        withSqliteTurnDeadline(
            () => 80,
            () => db.prepare("SELECT 1").get(),
        );
    try {
        db.exec("PRAGMA busy_timeout=900");
        const setter = db.prepare("PRAGMA busy_timeout=800");
        expect(physicalTimeout()).toBe(800);
        harmlessRead();
        expect(physicalTimeout()).toBe(800);
        db.exec("PRAGMA busy_timeout=700");
        setter.get();
        const before = physicalTimeout();
        harmlessRead();
        expect(physicalTimeout()).toBe(before);
        const iterator = db.prepare("PRAGMA busy_timeout=600").iterate();
        const beforeIteration = physicalTimeout();
        harmlessRead();
        expect(physicalTimeout()).toBe(beforeIteration);
        db.exec("PRAGMA busy_timeout=500");
        iterator.next();
        const afterIteration = physicalTimeout();
        harmlessRead();
        expect(physicalTimeout()).toBe(afterIteration);
        iterator.return?.();
    } finally {
        db.close();
    }
});

for (const method of ["get", "all", "run", "values", "iterate"] as const) {
    test(`turn deadline bounds cached SELECT ${method}`, async () => {
        const nativeMethod = method === "iterate" ? "iterate.next" : method;
        await fixture(
            (sql, api) => sql === readSql && api === nativeMethod,
            async (db, path, timeouts) => {
                const statement = db.prepare(readSql) as unknown as ReturnType<
                    NativeDatabase["prepare"]
                >;
                const release = await hold(path);
                try {
                    bounded(
                        () =>
                            method === "iterate" ? statement.iterate().next() : statement[method](),
                        timeouts,
                    );
                    expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 900 });
                } finally {
                    await release();
                }
                expect(statement.get()).toEqual({ value: 1 });
            },
        );
    });
}

test("turn deadline bounds native exec reads", async () => {
    await fixture(
        (sql, method) => sql === readSql && method === "exec",
        async (db, path, timeouts) => {
            const release = await hold(path);
            try {
                bounded(() => db.exec(readSql), timeouts);
                expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 900 });
            } finally {
                await release();
            }
            db.exec(readSql);
        },
    );
});

test("turn deadline bounds native schema preparation", async () => {
    await fixture(
        (sql, method) => sql === readSql && method === "prepare",
        async (_db, path, timeouts) => {
            const release = await hold(path);
            const fresh = createSqliteTurnDatabase(path);
            fresh.exec("PRAGMA busy_timeout=900");
            try {
                try {
                    bounded(() => fresh.prepare(readSql), timeouts);
                    expect(fresh.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 900 });
                } finally {
                    await release();
                }
                expect(fresh.prepare(readSql).get()).toEqual({ value: 1 });
            } finally {
                fresh.close();
            }
        },
    );
});

test("turn deadline bounds COMMIT waiting for a reader", async () => {
    await fixture(
        (sql, method) => sql === "COMMIT" && method === "exec",
        async (db, path, timeouts) => {
            db.exec("BEGIN IMMEDIATE; UPDATE t SET value=value+1");
            const release = await hold(path, true);
            try {
                bounded(() => db.exec("COMMIT"), timeouts);
                expect(db.inTransaction).toBe(true);
                expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 900 });
            } finally {
                await release();
            }
            db.exec("COMMIT");
            expect(db.prepare(readSql).all()).toEqual([{ value: 2 }]);
        },
    );
});

test("turn deadline bounds execution inside a deferred transaction", async () => {
    await fixture(
        (sql, method) => sql === readSql && method === "get",
        async (db, path, timeouts) => {
            const read = db.prepare(readSql);
            db.exec("BEGIN DEFERRED");
            const release = await hold(path);
            try {
                bounded(() => read.get(), timeouts);
                expect(db.inTransaction).toBe(true);
                expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 900 });
            } finally {
                await release();
            }
            expect(read.get()).toEqual({ value: 1 });
            db.exec("ROLLBACK");
        },
    );
});

test("turn deadline preserves zero-timeout probes and detached work", async () => {
    await fixture(
        (sql, method) => sql === readSql && method === "get",
        async (db, path, timeouts) => {
            const read = db.prepare(readSql);
            const release = await hold(path);
            try {
                withSqliteTurnDeadline(
                    () => 80,
                    () => {
                        db.exec("PRAGMA busy_timeout=0");
                        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 0 });
                        expect(() => read.get()).toThrow(busy);
                        db.exec("PRAGMA busy_timeout=900");
                    },
                );
                expect(() =>
                    withSqliteTurnDeadline(
                        () => 0,
                        () => withoutSqliteTransformPass(() => read.get()),
                    ),
                ).toThrow(busy);
                expect(timeouts).toEqual([0, 900]);
                expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 900 });
            } finally {
                await release();
            }
            expect(read.get()).toEqual({ value: 1 });
        },
    );
});
