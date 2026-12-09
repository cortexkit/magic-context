import { Database as NativeDatabase } from "bun:sqlite";
import { expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    Database,
    guardSqliteTransformPass,
    SqliteAcquisitionBusyError,
    withSqliteBackgroundWriter,
    withSqliteTransformPass,
} from "./sqlite";
import { observeSqliteBusy } from "./sqlite-busy-test-support";
import {
    startGatedSqliteLocker,
    startGatedSqliteWriteLocker,
} from "./sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "./test-temp-dir";

function fixture() {
    const dir = createTestTempDirFromPath(join(tmpdir(), "mc-busy-review-"));
    const path = join(dir, "context.db");
    const db = new Database(path);
    db.exec("PRAGMA busy_timeout=5000; CREATE TABLE result(id INTEGER PRIMARY KEY, n INTEGER)");
    db.exec("INSERT INTO result VALUES (1, 0)");
    return {
        db,
        path,
        close() {
            db.close();
            rmSync(dir, { recursive: true, force: true });
        },
    };
}

for (const method of ["run", "get", "all"] as const) {
    test(`a rollback-journal commit BUSY retries ${method} exactly once after the reader leaves`, () => {
        const sql = "UPDATE result SET n = n + 1 WHERE id = 1 RETURNING n";
        let reader: NativeDatabase | undefined;
        let probeToRestore: ReturnType<typeof observeSqliteBusy> | undefined;
        let opened: ReturnType<typeof fixture> | undefined;
        try {
            const probe = observeSqliteBusy(
                (statement, api) => statement === sql && api === method,
                (timeout) => {
                    // End the reader between the real zero-wait failure and the native retry.
                    if (timeout === 2000) reader?.exec("COMMIT");
                },
            );
            probeToRestore = probe;
            opened = fixture();
            const { db, path } = opened;
            const statement = db.prepare(sql);
            reader = new NativeDatabase(path);
            reader.exec("BEGIN; SELECT * FROM result");
            expect(() => withSqliteTransformPass(() => statement[method]())).not.toThrow();
            expect(probe.timeouts).toEqual([0, 2000]);
            expect(reader.inTransaction).toBe(false);
            expect(db.prepare("SELECT * FROM result").all()).toEqual([{ id: 1, n: 1 }]);
            expect(db.inTransaction).toBe(false);
        } finally {
            reader?.close();
            opened?.close();
            probeToRestore?.restore();
        }
    });
}

test("a rollback-journal commit BUSY runs exec once and can be retried after the reader leaves", async () => {
    const sql = "UPDATE result SET n = n + 1 WHERE id = 1";
    const probe = observeSqliteBusy((statement, method) => statement === sql && method === "exec");
    const { db, path, close } = fixture();
    const locker = await startGatedSqliteLocker(path, { read: "SELECT * FROM result" });
    try {
        const attempt = () => withSqliteTransformPass(() => db.exec(sql));
        expect(attempt).toThrow(SqliteAcquisitionBusyError);
        expect(probe.timeouts).toEqual([2000]);
        expect(db.prepare("SELECT * FROM result").all()).toEqual([{ id: 1, n: 0 }]);
        expect(db.inTransaction).toBe(false);
        locker.release();
        expect(await locker.exited).toBe(0);
        attempt();
        expect(db.prepare("SELECT * FROM result").all()).toEqual([{ id: 1, n: 1 }]);
        expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
    } finally {
        locker.release();
        await locker.exited;
        close();
        probe.restore();
    }
});

for (const scope of ["foreground", "background", "unscoped"] as const) {
    test(`exec in ${scope} does not wait on an unrelated attached database schema`, async () => {
        const probe = observeSqliteBusy(
            (sql, method) => method === "exec" && sql.includes("UPDATE "),
        );
        const main = fixture();
        const aux = fixture();
        main.db.prepare("ATTACH DATABASE ? AS aux").run(aux.path);
        const locker = await startGatedSqliteLocker(aux.path, "exclusive");
        try {
            expect(() => main.db.exec("UPDATE aux.result SET n = n + 1")).toThrow(
                expect.objectContaining({ code: "SQLITE_BUSY" }),
            );
            const operation = () => main.db.exec("UPDATE main.result SET n = n + 1");
            expect(() => {
                if (scope === "foreground") {
                    withSqliteTransformPass(() => {
                        guardSqliteTransformPass({ assert() {}, remainingMs: () => 75 });
                        operation();
                    });
                } else if (scope === "background") withSqliteBackgroundWriter(operation);
                else operation();
            }).not.toThrow();
            expect(main.db.prepare("SELECT n FROM main.result").get()).toEqual({ n: 1 });
            locker.release();
            expect(await locker.exited).toBe(0);
            expect(aux.db.prepare("SELECT n FROM result").get()).toEqual({ n: 0 });
        } finally {
            locker.release();
            await locker.exited;
            main.close();
            aux.close();
            probe.restore();
        }
    });
}

for (const location of ["main", "aux"] as const) {
    test(`BUSY retries leave single-statement effects atomic in ${location}, including AFTER triggers`, async () => {
        let activeSql: string | undefined;
        const probe = observeSqliteBusy((sql, method) => sql === activeSql && method === "all");
        const main = fixture();
        const aux = fixture();
        main.db.prepare("ATTACH DATABASE ? AS aux").run(aux.path);
        main.db.exec("CREATE TABLE audit(n INTEGER)");
        main.db.exec(`CREATE TEMP TRIGGER audit_insert AFTER INSERT ON ${location}.result
            BEGIN INSERT INTO audit VALUES (new.n); END`);
        main.db.exec(`CREATE TEMP TRIGGER audit_update AFTER UPDATE ON ${location}.result
            BEGIN INSERT INTO audit VALUES (new.n); END`);
        main.db.exec(`CREATE TEMP TRIGGER audit_delete AFTER DELETE ON ${location}.result
            BEGIN INSERT INTO audit VALUES (old.n); END`);
        const forms = [
            `INSERT INTO ${location}.result VALUES (2, 10)`,
            `INSERT OR IGNORE INTO ${location}.result VALUES (2, 20)`,
            `INSERT OR REPLACE INTO ${location}.result VALUES (2, 30)`,
            `INSERT INTO ${location}.result VALUES (2, 40) ON CONFLICT(id) DO UPDATE SET n=n+1`,
            `UPDATE ${location}.result SET n=n+1 WHERE id=2`,
            `DELETE FROM ${location}.result WHERE id=2`,
        ];
        try {
            for (const sql of forms) {
                activeSql = `${sql} RETURNING *`;
                const statement = main.db.prepare(activeSql);
                probe.timeouts.length = 0;
                const locker = await startGatedSqliteWriteLocker(
                    location === "main" ? main.path : aux.path,
                );
                const before = main.db
                    .prepare(`SELECT * FROM ${location}.result ORDER BY id`)
                    .all();
                const beforeAudit = main.db.prepare("SELECT * FROM audit").all();
                try {
                    expect(() => withSqliteTransformPass(() => statement.all())).toThrow(
                        SqliteAcquisitionBusyError,
                    );
                    expect(probe.timeouts).toEqual([0, 2000]);
                    expect(
                        main.db.prepare(`SELECT * FROM ${location}.result ORDER BY id`).all(),
                    ).toEqual(before);
                    expect(main.db.prepare("SELECT * FROM audit").all()).toEqual(beforeAudit);
                    expect(main.db.inTransaction).toBe(false);
                } finally {
                    locker.release();
                    expect(await locker.exited).toBe(0);
                }
                await withSqliteTransformPass(() => statement.all());
            }
            expect(main.db.prepare(`SELECT * FROM ${location}.result ORDER BY id`).all()).toEqual([
                { id: 1, n: 0 },
            ]);
            expect(main.db.prepare("SELECT * FROM audit").all()).toEqual([
                { n: 10 },
                { n: 30 },
                { n: 31 },
                { n: 32 },
                { n: 32 },
            ]);
        } finally {
            main.close();
            aux.close();
            probe.restore();
        }
    });
}

test("an attached DML-only committed prefix is not replayed after a later BUSY", async () => {
    const sql = "UPDATE free.result SET n=n+1; UPDATE blocked.result SET n=n+1";
    const probe = observeSqliteBusy((statement, method) => statement === sql && method === "exec");
    const main = fixture();
    const free = fixture();
    const blocked = fixture();
    main.db.prepare("ATTACH DATABASE ? AS free").run(free.path);
    main.db.prepare("ATTACH DATABASE ? AS blocked").run(blocked.path);
    const locker = await startGatedSqliteWriteLocker(blocked.path);
    try {
        withSqliteTransformPass(() => {
            expect(() => main.db.exec(sql)).toThrow(SqliteAcquisitionBusyError);
        });
        expect(main.db.prepare("SELECT n FROM free.result").get()).toEqual({ n: 1 });
        expect(main.db.prepare("SELECT n FROM blocked.result").get()).toEqual({ n: 0 });
        expect(probe.timeouts).toEqual([2000]);
    } finally {
        locker.release();
        expect(await locker.exited).toBe(0);
        main.close();
        free.close();
        blocked.close();
        probe.restore();
    }
});

for (const location of ["main", "free"] as const) {
    test(`an ignored AUTOINCREMENT prefix in ${location} is committed only once before a later BUSY`, async () => {
        const sql = `INSERT OR IGNORE INTO ${location}.numbered(value) VALUES ('existing'); UPDATE blocked.result SET n=n+1`;
        const probe = observeSqliteBusy(
            (statement, method) => statement === sql && method === "exec",
        );
        const main = fixture();
        const free = fixture();
        const blocked = fixture();
        main.db.prepare("ATTACH DATABASE ? AS free").run(free.path);
        main.db.exec(`CREATE TABLE ${location}.numbered(id INTEGER PRIMARY KEY AUTOINCREMENT, value TEXT UNIQUE);
            INSERT INTO ${location}.numbered(value) VALUES ('existing')`);
        main.db.prepare("ATTACH DATABASE ? AS blocked").run(blocked.path);
        const locker = await startGatedSqliteWriteLocker(blocked.path);
        try {
            const before = main.db.prepare("SELECT total_changes() AS n").get();
            withSqliteTransformPass(() => {
                guardSqliteTransformPass({ assert() {}, remainingMs: () => 50 });
                expect(() => main.db.exec(sql)).toThrow(SqliteAcquisitionBusyError);
            });
            expect(main.db.prepare("SELECT total_changes() AS n").get()).toEqual(before);
            expect(
                main.db
                    .prepare(`SELECT seq FROM ${location}.sqlite_sequence WHERE name='numbered'`)
                    .get(),
            ).toEqual({ seq: 2 });
            expect(main.db.prepare(`SELECT * FROM ${location}.numbered`).all()).toEqual([
                { id: 1, value: "existing" },
            ]);
            expect(probe.timeouts).toEqual([50]);
        } finally {
            locker.release();
            expect(await locker.exited).toBe(0);
            main.close();
            free.close();
            blocked.close();
            probe.restore();
        }
    });
}

test("a WAL BUSY_SNAPSHOT in an explicit read transaction is not retried", () => {
    const { db, path, close } = fixture();
    db.exec("PRAGMA journal_mode=WAL");
    const other = new Database(path);
    try {
        db.exec("BEGIN; SELECT * FROM result");
        other.exec("UPDATE result SET n=n+1");
        withSqliteTransformPass(() => {
            expect(() => db.prepare("UPDATE result SET n=n+10").run()).toThrow("locked");
        });
        expect(db.inTransaction).toBe(true);
        db.exec("ROLLBACK");
        expect(db.prepare("SELECT n FROM result").get()).toEqual({ n: 1 });
    } finally {
        if (db.inTransaction) db.exec("ROLLBACK");
        other.close();
        close();
    }
});

test("a BUSY from an AFTER trigger writing an attached database rolls back the outer statement", async () => {
    const sql = "UPDATE main.result SET n=n+1 RETURNING n";
    const probe = observeSqliteBusy((statement, method) => statement === sql && method === "all");
    const main = fixture();
    const aux = fixture();
    main.db.prepare("ATTACH DATABASE ? AS aux").run(aux.path);
    // The TEMP trigger resolves an unqualified table in main first; give the
    // attached target its own name so the trigger must write the other file.
    main.db.exec("ALTER TABLE aux.result RENAME TO attached_result");
    main.db.exec(`CREATE TEMP TRIGGER update_aux AFTER UPDATE ON main.result
        BEGIN UPDATE attached_result SET n=n+1 WHERE id=1; END`);
    const statement = main.db.prepare(sql);
    const locker = await startGatedSqliteWriteLocker(aux.path);
    try {
        expect(() => withSqliteTransformPass(() => statement.all())).toThrow(
            SqliteAcquisitionBusyError,
        );
        expect(probe.timeouts).toEqual([0, 2000]);
        expect(main.db.prepare("SELECT n FROM main.result").get()).toEqual({ n: 0 });
        expect(main.db.prepare("SELECT n FROM aux.attached_result").get()).toEqual({ n: 0 });
        expect(main.db.inTransaction).toBe(false);
        locker.release();
        expect(await locker.exited).toBe(0);
        await withSqliteTransformPass(() => statement.all());
        expect(main.db.prepare("SELECT n FROM main.result").get()).toEqual({ n: 1 });
        expect(main.db.prepare("SELECT n FROM aux.attached_result").get()).toEqual({ n: 1 });
    } finally {
        locker.release();
        await locker.exited;
        main.close();
        aux.close();
        probe.restore();
    }
});
