import { expect, test } from "bun:test";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { runMigrations } from "../features/magic-context/migrations";
import {
    closeDatabase,
    initializeDatabase,
    openDatabase,
} from "../features/magic-context/storage-db";
import type {
    AutoSearchWorkerInput,
    AutoSearchWorkerReply,
} from "../hooks/magic-context/auto-search-worker-client";
import type { RawOrdinalWarmupReply } from "../hooks/magic-context/raw-ordinal-warmup";
import { Database } from "./sqlite";
import {
    applyCheckpointFullfsyncPragma,
    configureContextDatabasePragmas,
} from "./sqlite-context-pragmas";
import { createTestTempDir } from "./test-temp-dir";

function readCheckpointFullfsync(db: Database): number | undefined {
    return (
        db.prepare("PRAGMA checkpoint_fullfsync").get() as {
            checkpoint_fullfsync?: number;
        }
    ).checkpoint_fullfsync;
}

/** Backend default for a fresh connection: 0 on Linux, 1 on Apple SQLite (Bun/macOS). */
function readBackendDefault(): number | undefined {
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-default-");
    const db = new Database(join(dir, "default.db"));
    try {
        return readCheckpointFullfsync(db);
    } finally {
        db.close();
        cleanup();
    }
}

/** Record every exec statement while running `run`, then restore the wrapper. */
function captureExec(db: Database, run: () => void): string[] {
    const statements: string[] = [];
    const nativeExec = db.exec.bind(db);
    Object.defineProperty(db, "exec", {
        configurable: true,
        writable: true,
        value: (sql: string) => {
            statements.push(sql);
            return nativeExec(sql);
        },
    });
    try {
        run();
    } finally {
        Object.defineProperty(db, "exec", {
            configurable: true,
            writable: true,
            value: nativeExec,
        });
    }
    return statements;
}

function issuedFullfsync(statements: string[]): boolean {
    return statements.some((sql) => sql.includes("checkpoint_fullfsync"));
}

test("darwin writable connections issue checkpoint_fullfsync=ON and read it back", () => {
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-on-");
    const db = new Database(join(dir, "context.db"));
    try {
        const statements = captureExec(db, () =>
            configureContextDatabasePragmas(db, false, "darwin"),
        );
        expect(issuedFullfsync(statements)).toBe(true);
        expect(readCheckpointFullfsync(db)).toBe(1);
    } finally {
        db.close();
        cleanup();
    }
});

test("other platforms issue no checkpoint pragma, even on writable connections", () => {
    for (const platform of ["linux", "win32", "freebsd"] as const) {
        const { dir, cleanup } = createTestTempDir("mc-fullfsync-off-");
        const db = new Database(join(dir, "context.db"));
        try {
            const statements = captureExec(db, () =>
                configureContextDatabasePragmas(db, false, platform),
            );
            expect(issuedFullfsync(statements)).toBe(false);
        } finally {
            db.close();
            cleanup();
        }
    }
});

test("darwin read-only and in-memory connections issue no checkpoint pragma", () => {
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-ro-");
    const writer = new Database(join(dir, "context.db"));
    initializeDatabase(writer);
    writer.close();
    const reader = new Database(join(dir, "context.db"), { readonly: true });
    try {
        const statements = captureExec(reader, () =>
            configureContextDatabasePragmas(reader, true, "darwin"),
        );
        expect(issuedFullfsync(statements)).toBe(false);
    } finally {
        reader.close();
    }
    const memory = new Database(":memory:");
    try {
        const statements = captureExec(memory, () =>
            configureContextDatabasePragmas(memory, false, "darwin"),
        );
        expect(issuedFullfsync(statements)).toBe(false);
    } finally {
        memory.close();
        cleanup();
    }
});

test("the helper alone issues the pragma only for darwin writable connections", () => {
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-helper-");
    try {
        for (const platform of ["darwin", "linux"] as const) {
            const db = new Database(join(dir, `${platform}.db`));
            try {
                const statements = captureExec(db, () =>
                    applyCheckpointFullfsyncPragma(db, false, platform),
                );
                expect(issuedFullfsync(statements)).toBe(platform === "darwin");
                if (platform === "darwin") expect(readCheckpointFullfsync(db)).toBe(1);
            } finally {
                db.close();
            }
        }
        const db = new Database(join(dir, "ro-check.db"));
        try {
            const statements = captureExec(db, () =>
                applyCheckpointFullfsyncPragma(db, true, "darwin"),
            );
            expect(issuedFullfsync(statements)).toBe(false);
        } finally {
            db.close();
        }
    } finally {
        cleanup();
    }
});

test("openDatabase honors the injected platform for the checkpoint pragma", async () => {
    const backendDefault = readBackendDefault();
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-open-");
    try {
        const darwin = openDatabase({ dbPath: join(dir, "darwin.db"), platform: "darwin" });
        if (!darwin) throw new Error("openDatabase returned null for the darwin fixture");
        expect(readCheckpointFullfsync(darwin)).toBe(1);
        const linux = openDatabase({ dbPath: join(dir, "linux.db"), platform: "linux" });
        if (!linux) throw new Error("openDatabase returned null for the linux fixture");
        // No pragma issued: the connection keeps its backend default.
        expect(readCheckpointFullfsync(linux)).toBe(backendDefault);
    } finally {
        await closeDatabase();
        cleanup();
    }
});

test("initializeDatabase honors the injected platform for the checkpoint pragma", () => {
    const backendDefault = readBackendDefault();
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-init-");
    try {
        const darwin = new Database(join(dir, "darwin.db"));
        try {
            initializeDatabase(darwin, undefined, "darwin");
            expect(readCheckpointFullfsync(darwin)).toBe(1);
        } finally {
            darwin.close();
        }
        const linux = new Database(join(dir, "linux.db"));
        try {
            initializeDatabase(linux, undefined, "linux");
            expect(readCheckpointFullfsync(linux)).toBe(backendDefault);
        } finally {
            linux.close();
        }
    } finally {
        cleanup();
    }
});

function waitForReply<T>(worker: Worker, accept: (reply: T) => boolean, label: string): Promise<T> {
    return new Promise<T>((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`${label} timed out`)), 20_000);
        timer.unref?.();
        worker.on("message", (reply: T) => {
            if (accept(reply)) {
                clearTimeout(timer);
                resolve(reply);
            }
        });
        worker.on("error", (error) => {
            clearTimeout(timer);
            reject(error);
        });
        worker.on("exit", (code) => {
            clearTimeout(timer);
            reject(new Error(`${label} exited without reply: ${code}`));
        });
    });
}

function migratedContextDb(dir: string): string {
    const path = join(dir, "context.db");
    const db = new Database(path);
    try {
        initializeDatabase(db);
        runMigrations(db);
    } finally {
        db.close();
    }
    return path;
}

test("the FTS rowid-map backfill worker reports the checkpoint pragma on darwin", async () => {
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-rowid-");
    try {
        const path = migratedContextDb(dir);
        const backendDefault = readBackendDefault();
        for (const [platform, expected] of [
            ["darwin", 1],
            ["linux", backendDefault],
        ] as const) {
            const worker = new Worker(
                new URL("../hooks/magic-context/raw-ordinal-warmup-worker.ts", import.meta.url),
                {
                    workerData: {
                        path,
                        sessionId: "",
                        harness: "opencode",
                        ftsRowidBackfill: true,
                        platform,
                    },
                },
            );
            try {
                const reply = await waitForReply<RawOrdinalWarmupReply>(
                    worker,
                    (reply) => reply.kind !== "accepted",
                    `rowid backfill (${platform})`,
                );
                expect(reply.kind).toBe("fts-rowid-backfill");
                if (reply.kind === "fts-rowid-backfill") {
                    expect(reply.checkpointFullfsync).toBe(expected);
                }
            } finally {
                await worker.terminate();
            }
        }
    } finally {
        cleanup();
    }
});

test("the auto-search backfill worker reports the checkpoint pragma on darwin", async () => {
    const { dir, cleanup } = createTestTempDir("mc-fullfsync-embed-");
    try {
        const backendDefault = readBackendDefault();
        for (const [platform, expected] of [
            ["darwin", 1],
            ["linux", backendDefault],
        ] as const) {
            const input: AutoSearchWorkerInput = {
                job: "backfill",
                path: join(dir, `${platform}.db`),
                harness: "opencode",
                sessionId: "fullfsync",
                projectPath: "project",
                query: "hello",
                options: {},
                embeddingRuntimeEnabled: false,
                embeddingHostBusy: false,
                snapshot: null,
                platform,
            };
            const worker = new Worker(
                new URL("../hooks/magic-context/auto-search-worker.ts", import.meta.url),
                { workerData: input },
            );
            try {
                const reply = await waitForReply<AutoSearchWorkerReply>(
                    worker,
                    (reply) => reply.kind === "result",
                    `embedding backfill (${platform})`,
                );
                expect(reply.kind).toBe("result");
                if (reply.kind === "result") {
                    expect(reply.checkpointFullfsync).toBe(expected);
                }
            } finally {
                await worker.terminate();
            }
        }
    } finally {
        cleanup();
    }
});
