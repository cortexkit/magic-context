// Child process for storage-db-write-lock-reading.test.ts. Every step is
// reported as one JSON line on stdout and released by one byte on stdin, so the
// test decides the order and nothing depends on elapsed time.
//
// argv[2] = "old-writer": stands in for an older build creating its first
// tables. It sets the journal mode named by NEW_STORE_FIXTURE_JOURNAL, opens
// BEGIN IMMEDIATE, creates the pre-ledger tables and inserts two rows, and
// reports "writer-holding" with the transaction still open. On "c" it commits
// and stays alive with its connection open, as a running older build would. On
// "w" it writes one more old-shaped row and reports whether that worked. "q"
// ends it.
//
// argv[2] = "opener": opens the store named by MAGIC_CONTEXT_STORAGE_DIR with
// this checkout's opener (NEW_STORE_FIXTURE_ASYNC=1 for the asynchronous one).
// The process list it sees is injected: each PID in NEW_STORE_FIXTURE_PI_PIDS is
// a live Pi harness. It pauses once between the unlocked "no tables" reading and
// the reading under the write lock, reports "paused-between-readings" and waits
// for "m". It then reports the open's result and the probe counts, and exits.
import type { execFileSync } from "node:child_process";
import { readSync } from "node:fs";
import {
    __resetRpcIdentityTestHooks,
    __setAsyncProcessProbeForTests,
    __setRpcIdentityTestHooks,
} from "../../../shared/rpc-utils";
import { Database } from "../../../shared/sqlite";
import * as storage from "../storage-db";

function report(event: Record<string, unknown>): void {
    process.stdout.write(`${JSON.stringify({ pid: process.pid, ...event })}\n`);
}

function readCommand(): string {
    const byte = Buffer.alloc(1);
    if (readSync(0, byte, 0, 1, null) !== 1) throw new Error("stdin ended");
    return byte.toString();
}

function waitForInput(expected: string): void {
    const command = readCommand();
    if (command !== expected) throw new Error(`expected "${expected}" on stdin, got "${command}"`);
}

/** The schema a store had before the migration ledger existed, with user rows. */
const PRE_LEDGER_SQL = `
    CREATE TABLE session_notes (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id TEXT NOT NULL,
        content TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE smart_notes (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        project_path TEXT NOT NULL,
        content TEXT NOT NULL,
        surface_condition TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'pending',
        created_session_id TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        last_checked_at INTEGER,
        ready_at INTEGER,
        ready_reason TEXT
    );
    INSERT INTO session_notes(session_id, content, created_at) VALUES ('legacy-session', 'keep session', 1);
    INSERT INTO smart_notes(project_path, content, surface_condition, created_session_id, created_at, updated_at)
        VALUES ('/legacy', 'keep smart', 'always', 'legacy-session', 2, 2);
`;

const role = process.argv[2];
if (role === "old-writer") {
    const dbPath = `${process.env.MAGIC_CONTEXT_STORAGE_DIR}/context.db`;
    const db = new Database(dbPath);
    db.exec(`PRAGMA journal_mode=${process.env.NEW_STORE_FIXTURE_JOURNAL}`);
    db.exec("BEGIN IMMEDIATE");
    db.exec(PRE_LEDGER_SQL);
    report({ event: "writer-holding" });
    waitForInput("c");
    db.exec("COMMIT");
    report({ event: "writer-committed" });
    for (let command = readCommand(); command !== "q"; command = readCommand()) {
        if (command !== "w") throw new Error(`unexpected command "${command}"`);
        let error: string | null = null;
        try {
            db.prepare(
                "INSERT INTO session_notes(session_id, content, created_at) VALUES ('legacy-session', 'written later', 3)",
            ).run();
        } catch (caught) {
            error = caught instanceof Error ? caught.message : String(caught);
        }
        report({ event: "old-write", error });
    }
    db.close();
} else if (role === "opener") {
    const piPids = (process.env.NEW_STORE_FIXTURE_PI_PIDS ?? "").split(",").filter(Boolean);
    const probes = { processList: 0, asyncProcessList: 0 };
    __setRpcIdentityTestHooks({
        platform: "linux",
        processListExecFileSync: (() => {
            probes.processList++;
            return piPids
                .map(
                    (pid) =>
                        ` ${pid} node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n`,
                )
                .join("");
        }) as typeof execFileSync,
    });
    __setAsyncProcessProbeForTests(async () => {
        probes.asyncProcessList++;
        return piPids
            .map(
                (pid) =>
                    ` ${pid}     1 Thu Jan  1 12:00:00 2026 node /opt/node_modules/@mariozechner/pi-coding-agent/dist/cli.js\n`,
            )
            .join("");
    });
    let paused = false;
    storage.__setNewStoreReadingHookForTests(() => {
        if (paused) return;
        paused = true;
        report({ event: "paused-between-readings" });
        waitForInput("m");
    });
    let db: Awaited<ReturnType<typeof storage.openDatabaseAsync>> = null;
    let error: string | null = null;
    try {
        db =
            process.env.NEW_STORE_FIXTURE_ASYNC === "1"
                ? await storage.openDatabaseAsync()
                : storage.openDatabase();
    } catch (caught) {
        error = caught instanceof Error ? caught.message : String(caught);
    }
    const result = {
        event: "open-result",
        version: db ? storage.getPersistedSchemaVersion(db) : null,
        refusal: storage.getMigrationOnOpenRefusal(),
        error,
        probes,
    };
    // Close before reporting: the report releases the writer's next write, and
    // in rollback-journal mode that write must not meet this connection.
    await storage.closeDatabase();
    __resetRpcIdentityTestHooks();
    report(result);
} else {
    throw new Error(`unknown role ${role}`);
}
