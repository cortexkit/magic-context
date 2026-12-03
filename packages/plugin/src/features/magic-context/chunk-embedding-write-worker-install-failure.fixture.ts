import { Database } from "../../shared/sqlite";

const exec = Database.prototype.exec;
Database.prototype.exec = function (this: Database, sql: string) {
    if (sql.includes("CREATE TEMP TRIGGER IF NOT EXISTS mc_chunk_scope_binding_bi")) {
        throw new Error("worker cannot create temp triggers");
    }
    return exec.call(this, sql);
};

await import("./chunk-embedding-write-worker");
