// Child process for storage-db-new-store-processes.test.ts. It opens the store
// named by MAGIC_CONTEXT_STORAGE_DIR with this checkout's openDatabase() and
// reports the result as one JSON line on stdout.
//
// argv[2] is "hold" or "open". A holder stands in for a live Pi or Oh My Pi
// host: the test adds an argument carrying the "pi-coding-agent" marker, which
// the plugin's process-list probe confirms as a Pi harness. A holder pauses
// right after its SQLite handle is open and before the schema fence and the
// migration guard (the onBootBusyTimeout hook) until the test writes "m" to its
// stdin. After its open it stays alive, as a running host would, until the
// test writes "q". Nothing here depends on elapsed time.
import { readSync } from "node:fs";
import {
    closeDatabase,
    getMigrationOnOpenRefusal,
    getPersistedSchemaVersion,
    openDatabase,
} from "../storage-db";

function report(event: Record<string, unknown>): void {
    process.stdout.write(`${JSON.stringify({ pid: process.pid, ...event })}\n`);
}

function waitForInput(expected: string): void {
    const byte = Buffer.alloc(1);
    const read = readSync(0, byte, 0, 1, null);
    if (read !== 1 || byte.toString() !== expected) {
        throw new Error(
            `expected "${expected}" on stdin, got ${read === 1 ? byte.toString() : "end of input"}`,
        );
    }
}

const holder = process.argv[2] === "hold";
let db: ReturnType<typeof openDatabase> = null;
let error: string | null = null;
try {
    db = openDatabase({
        onBootBusyTimeout: () => {
            if (!holder) return;
            report({ event: "handle-open-before-guard" });
            waitForInput("m");
        },
    });
} catch (caught) {
    error = caught instanceof Error ? caught.message : String(caught);
}
report({
    event: "open-result",
    version: db ? getPersistedSchemaVersion(db) : null,
    refusal: getMigrationOnOpenRefusal(),
    error,
});
if (holder) waitForInput("q");
await closeDatabase();
