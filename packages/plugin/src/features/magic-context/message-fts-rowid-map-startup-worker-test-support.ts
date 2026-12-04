import { appendFileSync } from "node:fs";
import { observeSqliteBusy } from "../../shared/sqlite-busy-test-support";

// The startup job has its own SQLite prototypes. Install the probe on that
// thread, then run the ordinary reusable-worker entry with its real job inputs.
let path: string;
observeSqliteBusy(
    (sql, method, db) => {
        if (method !== "exec" || sql !== "BEGIN IMMEDIATE") return false;
        path = db.filename;
        return true;
    },
    (timeout) => appendFileSync(`${path}.busy-attempts`, `${timeout}\n`),
);
await import("../../hooks/magic-context/raw-ordinal-warmup-worker");
