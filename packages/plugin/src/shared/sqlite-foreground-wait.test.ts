import { expect, spyOn, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { StorageBusyRefusalError } from "../hooks/magic-context/storage-busy-refusal";
import { createMessagesTransformHandler } from "../plugin/messages-transform";
import { log } from "./logger";
import {
    Database,
    guardSqliteTransformPass,
    registerSqliteDiagnosticSink,
    SqliteAcquisitionBusyError,
    withPrivilegedWriter,
    withSqliteTransformPass,
} from "./sqlite";
import { observeSqliteBusy } from "./sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "./sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "./test-temp-dir";

function fixture() {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-foreground-wait-"));
    const path = join(dir, "context.db");
    const db = new Database(path);
    db.exec(`
        PRAGMA journal_mode=WAL;
        PRAGMA busy_timeout=5000;
        CREATE TABLE context_privilege_state(id INTEGER PRIMARY KEY, enabled INTEGER);
        CREATE TABLE result(value TEXT);
    `);
    return {
        db,
        path,
        close() {
            db.close();
            rmSync(dir, { recursive: true, force: true });
        },
    };
}

for (const refused of [false, true]) {
    test(
        refused
            ? "a transform refuses exhausted in-pass writer acquisition without raw fallback and logs the wait"
            : "a transform commits and serves managed output after a contended in-pass writer releases",
        async () => {
            let now = 0;
            let watched: unknown;
            let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
            let opened: ReturnType<typeof fixture> | undefined;
            let clockToRestore: ReturnType<typeof spyOn<typeof performance, "now">> | undefined;
            let locker: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
            // The busy probe must be installed before the fixture opens its
            // connection. Install it and run every fallible setup inside the
            // try, so a failed open cannot leave the probe installed for the
            // following tests.
            try {
                const probe = observeSqliteBusy(
                    (sql, method, connection) =>
                        connection === watched && sql === "BEGIN IMMEDIATE" && method === "exec",
                    () => {
                        now += refused ? 2000 : 1000;
                    },
                );
                probeToRestore = probe;
                opened = fixture();
                const { db, path } = opened;
                watched = db;
                const sessionId = `foreground-wait-${refused}`;
                const output = {
                    messages: [
                        {
                            info: { id: "u", sessionID: sessionId, role: "user" },
                            parts: [
                                { type: "text", text: "raw input must not be served on failure" },
                            ],
                        },
                    ],
                };
                let refusals = 0;
                let served = false;
                const clock = spyOn(performance, "now").mockImplementation(() => now);
                clockToRestore = clock;
                const diagnostics: string[] = [];
                registerSqliteDiagnosticSink((line) => diagnostics.push(line));
                const handler = createMessagesTransformHandler({
                    onRefusal: async (id) => {
                        expect(id).toBe(sessionId);
                        refusals++;
                    },
                    magicContext: {
                        "experimental.chat.messages.transform": async (_input, result) => {
                            // Start the competing writer only once the transform callback begins;
                            // otherwise the wrapper's yielding lock check would absorb the wait.
                            locker = await startGatedSqliteWriteLocker(path);
                            const write = () =>
                                withPrivilegedWriter(db, () => {
                                    db.prepare("INSERT INTO result VALUES ('managed')").run();
                                });
                            if (refused) write();
                            else {
                                expect(write).toThrow(SqliteAcquisitionBusyError);
                                expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
                                locker.release();
                                expect(await locker.exited).toBe(0);
                                write();
                            }
                            (result.messages[0].parts[0] as { text: string }).text =
                                "managed output";
                        },
                    },
                });
                const pass = handler({}, output as Parameters<typeof handler>[1]).then(
                    (messages) => {
                        served = true;
                        return messages;
                    },
                );
                if (!refused) {
                    await pass;
                    expect(served).toBe(true);
                    expect(refusals).toBe(0);
                    expect(output.messages[0].parts[0].text).toBe("managed output");
                    expect(db.prepare("SELECT * FROM result").all()).toEqual([
                        { value: "managed" },
                    ]);
                    expect(probe.timeouts).toEqual([2000, 1000]);
                } else {
                    await expect(pass).rejects.toBeInstanceOf(StorageBusyRefusalError);
                    expect(served).toBe(false);
                    expect(refusals).toBe(1);
                    expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
                    expect(probe.timeouts).toEqual([2000]);
                    const busy = diagnostics.filter((line) => line.includes("outcome=busy"));
                    expect(busy).toHaveLength(1);
                    expect(busy[0]).toContain("lane=foreground");
                    expect(busy[0]).toContain("acquire_ms=2000 attempts=1");
                }
                expect(db.inTransaction).toBe(false);
                expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
            } finally {
                registerSqliteDiagnosticSink(log);
                clockToRestore?.mockRestore();
                locker?.release();
                if (locker) expect(await locker.exited).toBe(0);
                opened?.close();
                probeToRestore?.restore();
            }
        },
    );
}

for (const refused of [false, true]) {
    test(`slow uncontended SQL preserves the autocommit budget before ${refused ? "refusal" : "success after release"}`, async () => {
        let now = 0;
        let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
        let opened: ReturnType<typeof fixture> | undefined;
        let clockToRestore: ReturnType<typeof spyOn<typeof performance, "now">> | undefined;
        let locker: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
        // The busy probe must be installed before the fixture opens its
        // connection. Install it and run every fallible setup inside the
        // try, so a failed open cannot leave the probe installed for the
        // following tests.
        try {
            const probe = observeSqliteBusy(
                (sql, method) => method === "run" && sql.startsWith("INSERT INTO result"),
                () => {
                    now += 3000;
                },
            );
            probeToRestore = probe;
            opened = fixture();
            const { db, path } = opened;
            const clock = spyOn(performance, "now").mockImplementation(() => now);
            clockToRestore = clock;
            let served = false;
            let refusals = 0;
            const output = {
                messages: [
                    {
                        info: { id: "u", sessionID: "slow", role: "user" },
                        parts: [{ type: "text", text: "raw" }],
                    },
                ],
            };
            const handler = createMessagesTransformHandler({
                onRefusal: async () => {
                    refusals++;
                },
                magicContext: {
                    "experimental.chat.messages.transform": async (_input, result) => {
                        // This write succeeds without contention, and the stubbed
                        // `performance.now` jumps forward when it enters SQLite, so it
                        // looks slow. Time a statement spends executing must not be
                        // charged to the lock-wait allowance; only waiting for a lock is.
                        db.prepare("INSERT INTO result VALUES ('uncontended')").run();
                        locker = await startGatedSqliteWriteLocker(path);
                        const write = () =>
                            db.prepare("INSERT INTO result VALUES ('managed')").run();
                        if (refused) write();
                        else {
                            expect(write).toThrow(SqliteAcquisitionBusyError);
                            expect(db.prepare("SELECT * FROM result").all()).toEqual([
                                { value: "uncontended" },
                            ]);
                            locker.release();
                            expect(await locker.exited).toBe(0);
                            write();
                        }
                        (result.messages[0].parts[0] as { text: string }).text = "managed";
                    },
                },
            });
            const pass = handler({}, output as Parameters<typeof handler>[1]).then(() => {
                served = true;
            });
            if (!refused) {
                await pass;
                expect(served).toBe(true);
                expect(refusals).toBe(0);
                expect(output.messages[0].parts[0].text).toBe("managed");
            } else {
                await expect(pass).rejects.toBeInstanceOf(StorageBusyRefusalError);
                expect(served).toBe(false);
                expect(refusals).toBe(1);
                expect(output.messages[0].parts[0].text).toBe("raw");
            }
            expect(probe.timeouts).toEqual(refused ? [0, 0, 2000] : [0, 0, 2000, 0]);
            expect(db.prepare("SELECT * FROM result ORDER BY rowid").all()).toEqual(
                refused
                    ? [{ value: "uncontended" }]
                    : [{ value: "uncontended" }, { value: "managed" }],
            );
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
        } finally {
            clockToRestore?.mockRestore();
            locker?.release();
            if (locker) expect(await locker.exited).toBe(0);
            opened?.close();
            probeToRestore?.restore();
        }
    });
}

test("BUSY autocommit probes do not double-apply INSERT OR IGNORE, UPSERT or RETURNING", async () => {
    let activeSql: string | undefined;
    let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
    let opened: ReturnType<typeof fixture> | undefined;
    // The busy probe must be installed before the fixture opens its
    // connection. Install it and run every fallible setup inside the
    // try, so a failed open cannot leave the probe installed for the
    // following tests.
    try {
        const probe = observeSqliteBusy(
            (sql, method) => sql === activeSql && ["run", "get", "all"].includes(method),
        );
        probeToRestore = probe;
        opened = fixture();
        const { db, path } = opened;
        db.exec(
            "CREATE TABLE counter(id INTEGER PRIMARY KEY, n INTEGER); INSERT INTO counter VALUES (1, 0)",
        );
        const forms = [
            ["INSERT OR IGNORE INTO counter VALUES (2, 1)", "run"],
            ["INSERT INTO counter VALUES (1, 1) ON CONFLICT(id) DO UPDATE SET n = n + 1", "run"],
            ["UPDATE counter SET n = n + 1 WHERE id = 1 RETURNING n", "get"],
            [
                "INSERT INTO counter VALUES (1, 1) ON CONFLICT(id) DO UPDATE SET n = n + 1 RETURNING n",
                "all",
            ],
        ] as const;
        for (const [sql, method] of forms) {
            activeSql = sql;
            const statement = db.prepare(sql);
            probe.timeouts.length = 0;
            const locker = await startGatedSqliteWriteLocker(path);
            const before = db.prepare("SELECT * FROM counter ORDER BY id").all();
            try {
                expect(() => withSqliteTransformPass(() => statement[method]())).toThrow(
                    SqliteAcquisitionBusyError,
                );
                expect(probe.timeouts).toEqual([0, 2000]);
                expect(db.prepare("SELECT * FROM counter ORDER BY id").all()).toEqual(before);
                expect(db.inTransaction).toBe(false);
                expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
            } finally {
                locker.release();
                expect(await locker.exited).toBe(0);
            }
            await withSqliteTransformPass(() => statement[method]());
        }
        expect(db.prepare("SELECT * FROM counter ORDER BY id").all()).toEqual([
            { id: 1, n: 3 },
            { id: 2, n: 1 },
        ]);
    } finally {
        opened?.close();
        probeToRestore?.restore();
    }
});

test("many contended autocommit writes share at most two seconds of lock waiting", async () => {
    let now = 0;
    let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
    let opened: ReturnType<typeof fixture> | undefined;
    let holder: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
    let clockToRestore: ReturnType<typeof spyOn<typeof performance, "now">> | undefined;
    // The busy probe must be installed before the fixture opens its
    // connection. Install it and run every fallible setup inside the
    // try, so a failed open cannot leave the probe installed for the
    // following tests.
    try {
        const probe = observeSqliteBusy(
            (sql, method) => method === "run" && sql.includes("'one'"),
            (timeout) => {
                if (timeout !== 0) now += 400;
            },
        );
        probeToRestore = probe;
        opened = fixture();
        const { db, path } = opened;
        const locker = await startGatedSqliteWriteLocker(path);
        holder = locker;
        const clock = spyOn(performance, "now").mockImplementation(() => now);
        clockToRestore = clock;
        await withSqliteTransformPass(async () => {
            guardSqliteTransformPass({ assert() {}, remainingMs: () => 10 });
            for (let i = 0; i < 8; i++) {
                expect(() => db.prepare("INSERT INTO result VALUES ('one')").run()).toThrow(
                    SqliteAcquisitionBusyError,
                );
            }
            // Five charged retries exhaust 2000ms. All later retries must have
            // zero timeout even though the deadline still offers another 10ms.
            expect(probe.timeouts).toEqual([
                ...Array.from({ length: 5 }, () => [0, 10]).flat(),
                ...Array(6).fill(0),
            ]);
            expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
            locker.release();
            expect(await locker.exited).toBe(0);
            db.prepare("INSERT INTO result VALUES ('uncontended')").run();
        });
        expect(db.prepare("SELECT * FROM result").all()).toEqual([{ value: "uncontended" }]);
    } finally {
        clockToRestore?.mockRestore();
        holder?.release();
        if (holder) await holder.exited;
        opened?.close();
        probeToRestore?.restore();
    }
});

test("an exec script charges its single attempt without a zero-wait probe", () => {
    const { db, path, close } = fixture();
    const blocker = new Database(path);
    const timeouts: number[] = [];
    const nativeExec = db.exec.bind(db);
    const exec = spyOn(db, "exec").mockImplementation((sql) => {
        const timeout = /^PRAGMA busy_timeout=(\d+)$/.exec(sql);
        if (timeout) timeouts.push(Number(timeout[1]));
        return nativeExec(sql);
    });
    try {
        withSqliteTransformPass(() => {
            let now = 0;
            const clock = spyOn(performance, "now").mockImplementation(() => (now += 2500));
            try {
                db.exec(
                    "INSERT INTO result VALUES ('prefix'); INSERT INTO result VALUES ('suffix')",
                );
            } finally {
                clock.mockRestore();
            }
            blocker.exec("BEGIN IMMEDIATE");
            expect(() => db.prepare("INSERT INTO result VALUES ('blocked')").run()).toThrow(
                SqliteAcquisitionBusyError,
            );
        });
        expect(timeouts).toEqual([2000, 5000, 0, 0, 5000]);
        expect(db.prepare("SELECT * FROM result").all()).toEqual([
            { value: "prefix" },
            { value: "suffix" },
        ]);
    } finally {
        exec.mockRestore();
        if (blocker.inTransaction) blocker.exec("ROLLBACK");
        blocker.close();
        close();
    }
});

test("an explicit transaction keeps its timeout and never probes or retries", () => {
    const { db, path, close } = fixture();
    const other = new Database(path);
    db.exec("PRAGMA busy_timeout=0; BEGIN; SELECT * FROM result");
    other.exec("INSERT INTO result VALUES ('other')");
    const exec = spyOn(db, "exec");
    try {
        withSqliteTransformPass(() => {
            expect(() => db.prepare("INSERT INTO result VALUES ('stale')").run()).toThrow("locked");
        });
        expect(exec).not.toHaveBeenCalled();
        expect(db.inTransaction).toBe(true);
        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 0 });
    } finally {
        exec.mockRestore();
        if (db.inTransaction) db.exec("ROLLBACK");
        other.close();
        close();
    }
});

for (const mode of ["BEGIN", "autocommit"]) {
    test(`foreground ${mode} wait is capped by the pass deadline`, async () => {
        const sql = "INSERT INTO result VALUES ('late')";
        let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
        let opened: ReturnType<typeof fixture> | undefined;
        let holder: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
        // The busy probe must be installed before the fixture opens its
        // connection. Install it and run every fallible setup inside the
        // try, so a failed open cannot leave the probe installed for the
        // following tests.
        try {
            const probe = observeSqliteBusy((statement, method) =>
                mode === "BEGIN"
                    ? method === "exec" && statement === "BEGIN IMMEDIATE"
                    : method === "run" && statement === sql,
            );
            probeToRestore = probe;
            opened = fixture();
            const { db, path } = opened;
            const locker = await startGatedSqliteWriteLocker(path);
            holder = locker;
            const write = () => db.prepare(sql).run();
            const attempt = () =>
                withSqliteTransformPass(() => {
                    guardSqliteTransformPass({ assert() {}, remainingMs: () => 100 });
                    if (mode === "BEGIN") withPrivilegedWriter(db, write);
                    else write();
                });
            expect(attempt).toThrow(SqliteAcquisitionBusyError);
            expect(probe.timeouts).toEqual(mode === "BEGIN" ? [100] : [0, 100]);
            expect(db.prepare("SELECT * FROM result").all()).toEqual([]);
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
            locker.release();
            expect(await locker.exited).toBe(0);
            attempt();
            expect(db.prepare("SELECT * FROM result").all()).toEqual([{ value: "late" }]);
        } finally {
            holder?.release();
            if (holder) await holder.exited;
            opened?.close();
            probeToRestore?.restore();
        }
    });
}

test("an autocommit exec script never replays a committed prefix after BUSY", async () => {
    let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
    let mainFixture: ReturnType<typeof fixture> | undefined;
    let auxiliaryFixture: ReturnType<typeof fixture> | undefined;
    let freeFixture: ReturnType<typeof fixture> | undefined;
    let holder: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
    let clockToRestore: ReturnType<typeof spyOn<typeof performance, "now">> | undefined;
    // The busy probe must be installed before the fixtures open their
    // connections. Install it and run every fallible setup inside the
    // try, so a failed open cannot leave the probe installed for the
    // following tests.
    try {
        const probe = observeSqliteBusy(
            (sql, method) => method === "exec" && sql.includes("'blocked'"),
        );
        probeToRestore = probe;
        mainFixture = fixture();
        const main = mainFixture;
        auxiliaryFixture = fixture();
        const auxiliary = auxiliaryFixture;
        freeFixture = fixture();
        const free = freeFixture;
        main.db.prepare("ATTACH DATABASE ? AS aux").run(auxiliary.path);
        main.db.prepare("ATTACH DATABASE ? AS free").run(free.path);
        const locker = await startGatedSqliteWriteLocker(auxiliary.path);
        holder = locker;
        const clock = spyOn(performance, "now").mockReturnValue(0);
        clockToRestore = clock;
        withSqliteTransformPass(() => {
            guardSqliteTransformPass({ assert() {}, remainingMs: () => 100 });
            expect(() =>
                main.db.exec(
                    "INSERT INTO main.result VALUES ('prefix'); INSERT INTO aux.result VALUES ('blocked')",
                ),
            ).toThrow(SqliteAcquisitionBusyError);
            expect(() =>
                main.db.exec(
                    "CREATE TABLE applied_once(id); INSERT INTO aux.result VALUES ('blocked')",
                ),
            ).toThrow(SqliteAcquisitionBusyError);
            expect(() =>
                main.db.exec(
                    "CREATE TABLE free.applied_once(id); INSERT INTO aux.result VALUES ('blocked')",
                ),
            ).toThrow(SqliteAcquisitionBusyError);
        });
        expect(probe.timeouts).toEqual([100, 100, 100]);
        expect(main.db.prepare("SELECT * FROM main.result").all()).toEqual([{ value: "prefix" }]);
        expect(
            main.db.prepare("SELECT name FROM sqlite_schema WHERE name='applied_once'").all(),
        ).toHaveLength(1);
    } finally {
        clockToRestore?.mockRestore();
        holder?.release();
        if (holder) expect(await holder.exited).toBe(0);
        auxiliaryFixture?.close();
        mainFixture?.close();
        freeFixture?.close();
        probeToRestore?.restore();
    }
});
