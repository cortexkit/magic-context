import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { getHarness } from "../../shared/harness";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { createWorkerShutdown, getWorkerShutdownStats } from "../../shared/worker-shutdown";
import {
    type ChunkEmbeddingWorkerRequest,
    createChunkEmbeddingWriter,
} from "./chunk-embedding-writer";
import { readChunkScopeRepairRevision } from "./chunk-scope-repair-revision";
import { appendCompartments, getCompartments } from "./compartment-storage";
import { runMigrations } from "./migrations";
import {
    hasMisScopedCompartmentChunkEmbeddingsForProject,
    recordSessionProjectIdentity,
} from "./session-project-storage";
import { initializeDatabase } from "./storage-db";

test("closing the writer lets its worker close its connection and exit by itself", async () => {
    const { dir, cleanup } = createTestTempDir("mc-chunk-writer-");
    const db = new Database(join(dir, "context.db"));
    try {
        initializeDatabase(db);
        runMigrations(db);
        const before = getWorkerShutdownStats().get("chunk-embedding-writer") ?? {
            graceful: 0,
            forced: 0,
        };
        const writer = createChunkEmbeddingWriter(db);
        if (!writer) throw new Error("file-backed store has no writer");
        // One write, so the worker's writable connection has been used.
        await writer.project("git:chunk-writer", "ses-chunk-writer");
        await writer.close();
        expect(getWorkerShutdownStats().get("chunk-embedding-writer")).toEqual({
            graceful: before.graceful + 1,
            forced: before.forced,
        });
        db.exec("PRAGMA busy_timeout=0");
        db.exec("BEGIN IMMEDIATE");
        db.exec("ROLLBACK");
    } finally {
        db.close();
        cleanup();
    }
});

test("the worker writes chunk rows even when its temp triggers cannot be installed", async () => {
    const { dir, cleanup } = createTestTempDir("mc-chunk-writer-install-failure-");
    const path = join(dir, "context.db");
    const logPath = join(dir, "worker.log");
    const db = new Database(path);
    try {
        initializeDatabase(db);
        runMigrations(db);
        const sessionId = "ses-chunk-writer-fallback";
        const projectPath = "git:current";
        recordSessionProjectIdentity(db, sessionId, projectPath);
        appendCompartments(db, sessionId, [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 1,
                startMessageId: "msg_1",
                endMessageId: "msg_1",
                title: "fixture",
                content: "fixture",
                p1: "fixture",
            },
        ]);
        const compartmentId = getCompartments(db, sessionId)[0]!.id;
        const before = readChunkScopeRepairRevision(db)!;
        expect(before).not.toBeNull();
        const worker = new Worker(
            new URL("./chunk-embedding-write-worker-install-failure.fixture.ts", import.meta.url),
            {
                workerData: { path, harness: getHarness(), timeout: 1000 },
                env: {
                    ...process.env,
                    HOME: dir,
                    XDG_DATA_HOME: dir,
                    NODE_ENV: "production",
                    MAGIC_CONTEXT_LOG_PATH: logPath,
                    MAGIC_CONTEXT_LOG_SYNC: "1",
                },
            },
        );
        const shutdown = createWorkerShutdown(
            worker,
            "chunk-embedding-writer-install-failure",
            2_000,
        );
        try {
            const job: ChunkEmbeddingWorkerRequest = {
                kind: "replace",
                sourceKey: "fixture",
                rows: [
                    {
                        compartmentId,
                        sessionId,
                        projectPath: "git:old",
                        modelId: "fixture",
                        vector: new Float32Array([0.25, 0.75]),
                        window: {
                            windowIndex: 0,
                            startOrdinal: 1,
                            endOrdinal: 1,
                            text: "fixture",
                            chunkHash: "fixture",
                        },
                    },
                ],
            };
            const reply = await new Promise<{ error?: string }>((resolve, reject) => {
                worker.once("message", resolve);
                worker.once("error", reject);
                worker.once("exit", (code) =>
                    reject(new Error(`Worker exited before reply (${code})`)),
                );
                worker.postMessage(job);
            });
            expect(reply.error).toBeUndefined();
            expect(hasMisScopedCompartmentChunkEmbeddingsForProject(db, projectPath)).toBe(true);

            // With no triggers on the worker, the foreground sees only an external
            // commit, so registration can defer moving the misfiled chunk for up to 15 minutes.
            const after = readChunkScopeRepairRevision(db)!;
            expect(after.external).not.toBe(before.external);
            expect(after).toEqual({ ...before, external: after.external });
            const warnings = readFileSync(logPath, "utf8")
                .split("\n")
                .filter((line) => line.includes("chunk scope repair revision unreadable"));
            expect(warnings).toEqual([
                expect.stringContaining("worker cannot create temp triggers"),
            ]);
        } finally {
            await shutdown.close();
        }
    } finally {
        db.close();
        cleanup();
    }
});
