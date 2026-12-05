/// <reference types="bun-types" />

// Two-process checks of the first open of a store that holds no tables, forced
// in order through the onBootBusyTimeout hook and stdin bytes (see
// __tests__/new-store-open.fixture.ts), never through elapsed time. Every child
// runs this checkout's build, so no older build exists anywhere: a refusal here
// would only ever be the live-process migration guard counting an unrelated or
// same-build process, which a store that holds no tables must not do. Both
// holders pass the guard before either writes; a process that arrives while
// another is creating the store is a stated limit, pinned in
// storage-db-creation-window.test.ts.

import { afterEach, describe, expect, it } from "bun:test";
import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { LATEST_SUPPORTED_VERSION } from "./storage-db";

const FIXTURE = join(import.meta.dir, "__tests__", "new-store-open.fixture.ts");
/** The command-line marker the process-list probe confirms as a Pi harness. */
const PI_MARKER = "pi-coding-agent-new-store-probe";

interface OpenRecord {
    pid: number;
    event: string;
    version?: number | null;
    refusal?: unknown;
    error?: string | null;
}

interface Child {
    proc: ChildProcessWithoutNullStreams;
    next(): Promise<OpenRecord>;
    closed: Promise<unknown[]>;
}

const tempDirs: string[] = [];
const children: Child[] = [];

function makeRoot(): string {
    const root = createTestTempDirFromPath(join(tmpdir(), "storage-new-store-processes-"));
    tempDirs.push(root);
    return root;
}

/**
 * Start one opener on `storageDir` in a throwaway home. The environment is
 * built from scratch: NODE_ENV stays unset, because NODE_ENV=test would switch
 * the Pi process probe off and hide a guard that runs.
 */
function start(root: string, name: string, storageDir: string, mode: "hold" | "open"): Child {
    const home = join(root, name);
    mkdirSync(home, { recursive: true });
    const args = [FIXTURE, mode];
    if (mode === "hold") args.push(PI_MARKER);
    const proc = spawn(process.execPath, args, {
        cwd: home,
        env: {
            PATH: process.env.PATH ?? "",
            HOME: home,
            TMPDIR: home,
            XDG_CONFIG_HOME: join(home, "config"),
            XDG_DATA_HOME: join(home, "data"),
            XDG_STATE_HOME: join(home, "state"),
            XDG_RUNTIME_DIR: join(home, "runtime"),
            OPENCODE_DB: join(home, "opencode.db"),
            MAGIC_CONTEXT_STORAGE_DIR: storageDir,
            MAGIC_CONTEXT_LOG_PATH: join(home, "magic-context.log"),
        },
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
    });
    let stderr = "";
    proc.stderr.on("data", (chunk: Buffer) => {
        stderr += chunk.toString();
    });
    const records = createInterface({ input: proc.stdout })[Symbol.asyncIterator]();
    const child: Child = {
        proc,
        closed: once(proc, "close"),
        async next() {
            const { value, done } = await records.next();
            if (done) throw new Error(`${name} ended without a record; stderr:\n${stderr}`);
            return JSON.parse(value) as OpenRecord;
        },
    };
    children.push(child);
    return child;
}

function expectOpened(record: OpenRecord): void {
    expect(record).toMatchObject({
        event: "open-result",
        version: LATEST_SUPPORTED_VERSION,
        refusal: null,
        error: null,
    });
}

/** The parts of a store that a correct first open fixes: schema, migration rows, integrity. */
function describeStore(path: string): {
    schema: unknown[];
    migrations: unknown[];
    integrity: unknown;
} {
    const db = new Database(path, { readonly: true });
    try {
        return {
            schema: db
                .prepare(
                    "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
                )
                .all(),
            migrations: db.prepare("SELECT version FROM schema_migrations ORDER BY version").all(),
            integrity: db.prepare("PRAGMA integrity_check").get(),
        };
    } finally {
        closeQuietly(db);
    }
}

afterEach(async () => {
    for (const child of children.splice(0)) {
        // Only children this file started are on this list.
        if (!child.proc.stdin.writableEnded) child.proc.stdin.end();
        if (child.proc.exitCode === null && child.proc.signalCode === null) child.proc.kill();
        await child.closed;
    }
    for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

describe.skipIf(process.platform === "win32")(
    "the first open of a store that holds no tables, beside other processes",
    () => {
        it("#given a same-build Pi host alive on its own store #when another process creates a different store that holds no tables #then it opens", async () => {
            const root = makeRoot();
            const host = start(root, "host", join(root, "host-store"), "hold");
            expect((await host.next()).event).toBe("handle-open-before-guard");
            host.proc.stdin.write("m");
            expectOpened(await host.next());

            // The host is still running here; it has not been sent "q".
            const second = start(root, "second", join(root, "second-store"), "open");
            expectOpened(await second.next());
            expect(await second.closed).toEqual([0, null]);

            host.proc.stdin.end("q");
            expect(await host.closed).toEqual([0, null]);
        }, 60_000);

        it("#given two Pi hosts with handles open on one store that holds no tables, both before the guard #when they are released one after the other #then both open and the store equals one a single process created", async () => {
            const root = makeRoot();
            const shared = join(root, "shared-store");
            const first = start(root, "first", shared, "hold");
            const second = start(root, "second", shared, "hold");
            expect((await first.next()).event).toBe("handle-open-before-guard");
            expect((await second.next()).event).toBe("handle-open-before-guard");

            first.proc.stdin.write("m");
            expectOpened(await first.next());
            second.proc.stdin.write("m");
            expectOpened(await second.next());
            first.proc.stdin.end("q");
            second.proc.stdin.end("q");
            expect(await first.closed).toEqual([0, null]);
            expect(await second.closed).toEqual([0, null]);

            const reference = start(root, "reference", join(root, "reference-store"), "open");
            expectOpened(await reference.next());
            expect(await reference.closed).toEqual([0, null]);

            const created = describeStore(join(shared, "context.db"));
            expect(created.integrity).toEqual({ integrity_check: "ok" });
            expect(created).toEqual(describeStore(join(root, "reference-store", "context.db")));
        }, 60_000);
    },
);
