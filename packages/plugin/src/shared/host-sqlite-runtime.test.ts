import { expect, test } from "bun:test";
import { recordHostSqliteRuntime } from "./host-sqlite-runtime";
import { Database } from "./sqlite";

test("records SQLite from the existing connection once per host process", () => {
    const db = new Database(":memory:");
    const lines: string[] = [];
    const write = (line: string) => lines.push(line);
    try {
        const { version } = db.prepare("SELECT sqlite_version() AS version").get() as {
            version: string;
        };
        recordHostSqliteRuntime(db, "opencode2", write);
        recordHostSqliteRuntime(db, "opencode2", write);
        expect(lines).toEqual([
            `host SQLite runtime harness=opencode2 sqlite=${version} runtime=Bun version=${process.versions.bun} binding=bun:sqlite`,
        ]);
    } finally {
        db.close();
    }
});
