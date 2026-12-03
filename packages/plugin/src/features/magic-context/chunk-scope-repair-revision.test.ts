import { expect, spyOn, test } from "bun:test";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { readChunkScopeRepairRevision } from "./chunk-scope-repair-revision";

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
