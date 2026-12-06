// Child process for storage-db-new-store-processes.test.ts and
// storage-db-creation-window.test.ts. It opens the store named by
// MAGIC_CONTEXT_STORAGE_DIR with this checkout's openDatabase() and reports
// each step as one JSON line on stdout.
//
// argv[2] is "hold", "open" or "create". A holder stands in for a live Pi or
// Oh My Pi host: the test adds an argument carrying the "pi-coding-agent"
// marker, which the plugin's process-list probe confirms as a Pi harness. A
// holder pauses right after its SQLite handle is open and before the schema
// fence and the migration guard (the onBootBusyTimeout hook) until the test
// writes "m" to its stdin. After its open it stays alive, as a running host
// would, until the test writes "q".
//
// A creator ("create") pauses inside the first open's creation of the store,
// at the start of the migration whose version NEW_STORE_FIXTURE_PAUSE_IN_MIGRATION
// names. It then holds that migration's write transaction, so every earlier
// migration is committed and that one is not. It reports "paused-in-migration",
// waits for "m", finishes the open and stays alive until "q". The test may
// instead kill it while it is paused, which leaves the store as a crashed first
// creation leaves it. Nothing here depends on elapsed time.
import { readSync } from "node:fs";
import { MIGRATIONS } from "../migrations";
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

const mode = process.argv[2];
const holder = mode === "hold";
if (mode === "create") {
    const version = Number(process.env.NEW_STORE_FIXTURE_PAUSE_IN_MIGRATION);
    const migration = MIGRATIONS.find((candidate) => candidate.version === version);
    if (!migration) throw new Error(`no migration v${version} to pause in`);
    const up = migration.up;
    migration.up = (db) => {
        report({ event: "paused-in-migration", version });
        waitForInput("m");
        up(db);
    };
}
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
if (holder || mode === "create") waitForInput("q");
await closeDatabase();
