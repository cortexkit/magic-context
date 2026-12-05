import { expect, spyOn, test } from "bun:test";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import {
    readChunkScopeRepairRevision,
    tryInstallChunkScopeRepairTriggers,
} from "./chunk-scope-repair-revision";

test("an unreadable chunk scope revision returns null and warns once per handle", () => {
    const warn = spyOn(logger, "log").mockImplementation(() => {});
    const errors = [
        new Error("first revision read failed"),
        new Error("second revision read failed"),
    ];
    try {
        for (const error of errors) {
            const db = new Database(":memory:");
            db.exec(`CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                CREATE TABLE session_projects (session_id TEXT, harness TEXT, project_path TEXT);
                CREATE TABLE compartment_chunk_embeddings (session_id TEXT, harness TEXT, project_path TEXT);`);
            const prepare = db.prepare.bind(db);
            const read = spyOn(db, "prepare").mockImplementation((sql: string) => {
                const statement = prepare(sql);
                if (sql.includes("pragma_data_version")) {
                    Object.defineProperty(statement, "get", {
                        value: () => {
                            throw error;
                        },
                    });
                }
                return statement;
            });
            try {
                expect(readChunkScopeRepairRevision(db)).toBeNull();
                expect(readChunkScopeRepairRevision(db)).toBeNull();
            } finally {
                read.mockRestore();
                db.close();
            }
        }
        expect(warn.mock.calls).toEqual(
            errors.map((error) => [
                expect.stringContaining("chunk scope repair revision unreadable"),
                error,
            ]),
        );
    } finally {
        warn.mockRestore();
    }
});

test("failed eager and lazy trigger installs share one warning and can retry later", () => {
    const db = new Database(":memory:");
    db.exec(`CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE session_projects (session_id TEXT, harness TEXT, project_path TEXT);
        CREATE TABLE compartment_chunk_embeddings (session_id TEXT, harness TEXT, project_path TEXT);`);
    const originalExec = db.exec.bind(db);
    const error = new Error("cannot create temp triggers");
    const warn = spyOn(logger, "log").mockImplementation(() => {});
    let attempts = 0;
    const exec = spyOn(db, "exec").mockImplementation((sql: string) => {
        if (sql.includes("CREATE TEMP TRIGGER IF NOT EXISTS mc_chunk_scope_binding_bi")) {
            if (++attempts <= 2) throw error;
        }
        return originalExec(sql);
    });
    try {
        tryInstallChunkScopeRepairTriggers(db);
        expect(attempts).toBe(1);
        expect(readChunkScopeRepairRevision(db)).toBeNull();
        expect(attempts).toBe(2);
        expect(warn.mock.calls).toEqual([
            [expect.stringContaining("chunk scope repair revision unreadable"), error],
        ]);

        expect(readChunkScopeRepairRevision(db)).not.toBeNull();
        expect(attempts).toBe(3);
        expect(
            db.prepare("SELECT name FROM sqlite_temp_schema WHERE type = 'trigger'").all(),
        ).toHaveLength(4);
    } finally {
        exec.mockRestore();
        warn.mockRestore();
        db.close();
    }
});

test("the old chunk repair revision key is ignored and left intact", () => {
    const db = new Database(":memory:");
    try {
        db.exec(`CREATE TABLE schema_migrations_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE session_projects (session_id TEXT, harness TEXT, project_path TEXT);
            CREATE TABLE compartment_chunk_embeddings (session_id TEXT, harness TEXT, project_path TEXT);
            INSERT INTO schema_migrations_meta VALUES ('chunk_scope_repair_revision', 'legacy');`);
        const key = db.prepare("SELECT value FROM schema_migrations_meta WHERE key = ?");
        tryInstallChunkScopeRepairTriggers(db);
        expect(readChunkScopeRepairRevision(db)).toMatchObject({ binding: null, rows: null });
        db.exec(`INSERT INTO session_projects VALUES ('s', 'opencode', 'project');
            INSERT INTO compartment_chunk_embeddings VALUES ('s', 'opencode', 'project');`);
        expect(readChunkScopeRepairRevision(db)).toMatchObject({
            binding: expect.stringMatching(/^[0-9a-f]{32}$/),
            rows: expect.stringMatching(/^[0-9a-f]{32}$/),
        });
        expect(key.get("chunk_scope_repair_revision")).toEqual({ value: "legacy" });
    } finally {
        db.close();
    }
});
